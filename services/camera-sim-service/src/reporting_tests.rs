use std::net::SocketAddr;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::{Layer, Registry};

use super::{logging, reporting, run_with_reporting, Config, Server};

const FIXTURE_MODE: &str = "PTPSIM_REPORTING_TEST_CHILD";
const PRIVATE_DATA: &str = "private-fixture-data";
const INVALID_DSN: &str = "invalid-dsn-fixture-value";
const INVALID_DSN_WARNING: &str = "SENTRY_DSN is invalid. Sentry reporting is off.";

#[test]
fn error_layer_leaves_lower_levels_disabled() {
    let layer = reporting::error_layer::<Registry>();
    assert_eq!(layer.max_level_hint(), Some(LevelFilter::ERROR));
}

#[tokio::test]
async fn reports_errors_and_task_panics_without_application_data() {
    let (envelopes, _, _) = run_fixture(Some("valid"), false).await;
    let mut events = envelopes
        .iter()
        .flat_map(|body| {
            let mut lines = body.lines();
            let _: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            let pairs = lines.collect::<Vec<_>>();
            assert_eq!(pairs.len() % 2, 0);
            pairs
                .chunks_exact(2)
                .map(|pair| {
                    let header: Value = serde_json::from_str(pair[0]).unwrap();
                    assert_eq!(header["type"], "event");
                    serde_json::from_str::<Value>(pair[1]).unwrap()
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    events.sort_by_key(|event| event["level"].as_str() == Some("fatal"));
    assert_eq!(
        events.len(),
        4,
        "three error sites and one panic, with repeats suppressed"
    );

    for (event, (kind, label, function)) in events.iter().zip([
        ("tracing", "error", "emit_test_errors"),
        ("tracing", "error", "emit_test_errors"),
        ("tracing", "error", "emit_other_error"),
        ("panic", "panic", "panic_in_task"),
    ]) {
        assert_eq!(event["release"], "test-release");
        assert_eq!(event["environment"], "test-environment");
        for key in [
            "user",
            "request",
            "breadcrumbs",
            "extra",
            "tags",
            "server_name",
        ] {
            assert!(event.get(key).is_none(), "unexpected event field {key}");
        }
        assert!(event["contexts"].get("trace").is_none());
        let exception = &event["exception"]["values"][0];
        assert_eq!(exception["mechanism"]["type"], kind);
        assert_eq!(
            exception["value"].as_str().unwrap(),
            format!("{label} in camera_sim_service::reporting_tests (reporting_tests.rs)")
        );
        let frames = exception["stacktrace"]["frames"].as_array().unwrap();
        assert!(
            frames.iter().any(|frame| {
                frame["filename"] == "reporting_tests.rs"
                    && frame["lineno"].as_u64().is_some_and(|line| line > 0)
                    && frame["function"]
                        .as_str()
                        .is_some_and(|name| name.contains(function))
            }),
            "missing named source frame for {function}"
        );
        assert!(frames.iter().all(|frame| frame.get("abs_path").is_none()));
    }
    assert_ne!(
        events[0]["template"]["lineno"],
        events[1]["template"]["lineno"]
    );
    assert!(events.iter().all(|event| event["fingerprint"].is_array()));
    assert_eq!(events[0]["fingerprint"], events[1]["fingerprint"]);
    assert_ne!(events[0]["fingerprint"], events[2]["fingerprint"]);
    assert!(envelopes.iter().all(|body| !body.contains(PRIVATE_DATA)));
}

#[tokio::test]
async fn missing_empty_and_invalid_dsn_disable_reporting() {
    for dsn in [None, Some(""), Some(INVALID_DSN)] {
        let (envelopes, _, stdout) = run_fixture(dsn, false).await;
        assert!(envelopes.is_empty());
        assert!(!stdout.contains(INVALID_DSN));
        let warnings: Vec<Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["level"] == "WARN")
            .collect();
        if dsn == Some(INVALID_DSN) {
            let invalid_dsn_warnings: Vec<_> = warnings
                .iter()
                .filter(|entry| entry["fields"]["message"] == INVALID_DSN_WARNING)
                .collect();
            assert_eq!(invalid_dsn_warnings.len(), 1);
        } else {
            assert!(warnings
                .iter()
                .all(|entry| entry["fields"]["message"] != INVALID_DSN_WARNING));
        }
    }
}

#[tokio::test]
async fn unresponsive_intake_does_not_block_tasks_or_shutdown() {
    let (envelopes, elapsed, _) = run_fixture(Some("valid"), true).await;
    assert_eq!(
        envelopes.len(),
        1,
        "the intake must receive a request and withhold its reply"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "service took {elapsed:?} to exit"
    );
}

async fn run_fixture(dsn: Option<&str>, silent: bool) -> (Vec<String>, Duration, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let intake = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            tx.send(read_intake_request(&mut stream).await).unwrap();
            if silent {
                std::future::pending::<()>().await;
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    });

    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "reporting_tests::reporting_fixture",
            "--nocapture",
        ])
        .env(FIXTURE_MODE, if silent { "silent" } else { "normal" })
        .env("SENTRY_RELEASE", "test-release")
        .env("SENTRY_ENVIRONMENT", "test-environment")
        .env(
            "RUST_LOG",
            if dsn == Some("valid") { "off" } else { "warn" },
        )
        .env("TOKIO_WORKER_THREADS", "2")
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "SENTRY_DSN",
    ] {
        child.env_remove(name);
    }
    if let Some(dsn) = dsn {
        let dsn = if dsn == "valid" {
            format!("http://testing@{addr}/42")
        } else {
            dsn.to_owned()
        };
        child.env("SENTRY_DSN", dsn);
    }

    let start = Instant::now();
    let output = tokio::time::timeout(Duration::from_secs(12), child.output())
        .await
        .expect("reporting fixture hung")
        .unwrap();
    let elapsed = start.elapsed();
    intake.abort();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (
        std::iter::from_fn(|| rx.try_recv().ok()).collect(),
        elapsed,
        String::from_utf8(output.stdout).unwrap(),
    )
}

async fn read_intake_request(stream: &mut BufReader<TcpStream>) -> String {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /api/42/envelope/ HTTP/1.1\r\n");
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let mut body = vec![0; length.expect("envelope content length")];
    stream.read_exact(&mut body).await.unwrap();
    String::from_utf8(body).unwrap()
}

#[test]
fn reporting_fixture() {
    let Ok(mode) = std::env::var(FIXTURE_MODE) else {
        return;
    };
    run_with_reporting(
        logging::LogFormat::Json,
        logging::ColorChoice::Never,
        async {
            let media = tempfile::tempdir().unwrap();
            let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let server = Server::bind(Config {
                instance_id: "test".into(),
                profile: "fuji/gfx100ii".into(),
                connection: "app".into(),
                manifest_yaml: include_str!(
                    "../../../packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml"
                )
                .into(),
                media_root: media.path().into(),
                command_bind: Some(bind),
                liveview_bind: Some(bind),
                event_bind: Some(bind),
                knock_bind: None,
                pcss_init_fails: 0,
                pcss_shutter_enqueue_count: 0,
                control_bind: bind,
                liveview_dir: None,
                state_callback: None,
            })
            .await
            .unwrap();
            let control = server.control_addr();
            let (shutdown, shutdown_signal) = oneshot::channel();
            let server = tokio::spawn(server.run(shutdown_signal));

            if mode == "silent" {
                tracing::error!("intake failure test");
            }
            emit_failures().await;
            let mut http = TcpStream::connect(control).await.unwrap();
            http.write_all(
                b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            let mut response = String::new();
            http.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            shutdown.send(()).unwrap();
            server.await.unwrap();
            Ok(())
        },
    )
    .unwrap();
}

async fn emit_failures() {
    emit_test_errors();
    emit_other_error();
    let panic = tokio::spawn(async { PanicFixture::panic_in_task() });
    assert!(tokio::time::timeout(Duration::from_secs(1), panic)
        .await
        .expect("panic reporting must not wait for the intake")
        .unwrap_err()
        .is_panic());
}

#[inline(never)]
fn emit_test_errors() {
    tracing::warn!(data = PRIVATE_DATA, "warning");
    for _ in 0..50 {
        tracing::error!(
            tags.body = PRIVATE_DATA,
            address = PRIVATE_DATA,
            "error: {PRIVATE_DATA}"
        );
    }
    tracing::error!("shifted error: {PRIVATE_DATA}");
}

#[inline(never)]
fn emit_other_error() {
    tracing::error!("other error: {PRIVATE_DATA}");
}

struct PanicFixture;

impl PanicFixture {
    #[inline(never)]
    fn panic_in_task() {
        panic!("task panic: {PRIVATE_DATA}");
    }
}
