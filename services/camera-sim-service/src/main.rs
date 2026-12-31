//! Entry point: parse config, bind, install a SIGTERM handler, and serve until

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;

use camera_sim::{DatedCardFixtureConfig, StateOverlay};
use camera_sim_service::{Config, Server, MAX_LIVEVIEW_FPS};
use clap::Parser;

mod logging;
mod reporting;
#[cfg(test)]
mod reporting_tests;

#[derive(Parser)]
#[command(name = "camera-sim-service", about = "ptpsim camera simulator service")]
struct Args {
    /// Profile id (label only; e.g. fuji/gfx100ii). The rich manifest is passed via
    /// --manifest (e.g. .../gfx100ii.consolidated.yaml); fw deltas are overlays.
    #[arg(long, default_value = "fuji/gfx100ii")]
    profile: String,

    #[arg(long, default_value = "local")]
    instance_id: String,
    /// Manifest connection persona to serve.
    #[arg(long, default_value = "app")]
    connection: String,
    /// Path to the camera manifest YAML.
    #[arg(long)]
    manifest: PathBuf,
    /// Optional startup-state YAML/JSON overlay applied before any listener
    /// serves traffic.
    #[arg(long)]
    startup_state: Option<PathBuf>,
    /// Media card root (contains DCIM/...).
    #[arg(long)]
    media_root: PathBuf,
    /// PTP command socket bind. Unset uses the selected manifest connection port.
    #[arg(long)]
    command_bind: Option<SocketAddr>,
    /// Async event socket bind. Unset omits the socket when the selected
    /// connection has no event role.
    #[arg(long)]
    event_bind: Option<SocketAddr>,
    /// Live-view stream socket bind. Unset omits the socket when the selected
    /// connection has no live-view role.
    #[arg(long)]
    liveview_bind: Option<SocketAddr>,
    /// Optional PCSS UDP knock listener bind for LAN-fidelity wireless tethering.
    #[arg(long)]
    knock_bind: Option<SocketAddr>,
    /// Number of PCSS InitFail packets to emit before InitCommandAck.
    #[arg(long, default_value_t = 0)]
    pcss_init_fails: u32,
    /// PCSS handles to enqueue after each shutter sequence; 0 seeds all at startup.
    #[arg(long, default_value_t = 0)]
    pcss_shutter_enqueue_count: u32,
    /// Allow drained card handles to be enqueued again in a shutter-driven PCSS queue.
    #[arg(long, env = "PTPSIM_PCSS_REUSABLE_QUEUE")]
    pcss_reusable_queue: bool,
    /// Enable the opt-in deterministic dated card fixture with default settings.
    #[arg(
        long,
        env = "PTPSIM_DATED_CARD_FIXTURE",
        conflicts_with = "dated_card_config"
    )]
    dated_card_fixture: bool,
    /// Enable the opt-in deterministic dated card fixture from a YAML/JSON file
    /// (`ptpsim-dated-card-fixture/v1`).
    #[arg(long, conflicts_with = "dated_card_fixture")]
    dated_card_config: Option<PathBuf>,
    /// Control HTTP bind (loopback by default).
    #[arg(long, default_value = "127.0.0.1:8080")]
    control_bind: SocketAddr,
    /// Override the selected connection's built-in live-view JPEGs with .jpg
    /// files in filename order. An empty directory disables frames.
    /// Push delivery follows the manifest cadence (33 ms by default).
    /// Poll delivery sends a frame per successful poll.
    #[arg(long)]
    liveview_dir: Option<PathBuf>,
    /// Set continuous push live-view frames per second, overriding manifest timing and pauses.
    #[arg(long, env = "PTPSIM_LIVEVIEW_FPS", value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_LIVEVIEW_FPS)))]
    liveview_fps: Option<u32>,
    /// Configure a named local JPEG set for startup and live state overlays. Repeat for each set.
    #[arg(long = "liveview-fixture", value_name = "ID=DIR", value_parser = parse_liveview_fixture)]
    liveview_fixtures: Vec<(String, PathBuf)>,
    /// Optional observer URL. When set, the service POSTs a JSON snapshot of
    /// camera state (phase, session, device-property map, media object count) to
    /// this URL whenever it changes — fire-and-forget, debounced, never blocks
    /// the responder. e.g. the client application dev panel: http://127.0.0.1:8770/state
    #[arg(long)]
    state_callback: Option<String>,
    /// Opt-in BLE socket bind (e.g. 127.0.0.1:55750). Requires --ble-scenario.
    /// Serves the in-memory GATT responder over newline-delimited JSON
    /// (docs/TRANSPORTS.md "BLE socket").
    #[arg(long, requires = "ble_scenario")]
    ble_bind: Option<SocketAddr>,
    /// `ptpsim-ble-scenario/v1` YAML the BLE socket serves. Requires --ble-bind.
    #[arg(long, requires = "ble_bind")]
    ble_scenario: Option<PathBuf>,
    /// Allow a non-loopback --ble-bind. The BLE socket protocol has no
    /// authentication and can arm the PTP/IP init gate.
    #[arg(long, requires = "ble_bind")]
    ble_allow_non_loopback: bool,
    /// Log format. `auto` uses compact human logs on a terminal and JSON
    /// otherwise.
    #[arg(long, value_enum, default_value_t = logging::LogFormat::Auto)]
    log_format: logging::LogFormat,
    /// Color policy for compact logs. `auto` respects terminal detection and
    /// NO_COLOR.
    #[arg(long, value_enum, default_value_t = logging::ColorChoice::Auto)]
    color: logging::ColorChoice,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    run_with_reporting(args.log_format, args.color, serve(args))
}

fn run_with_reporting(
    format: logging::LogFormat,
    color: logging::ColorChoice,
    service: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let reporting = reporting::Reporting::init();
    logging::init(format, color, matches!(&reporting, Ok(Some(_))));
    let _reporting = reporting.unwrap_or_else(|_| {
        tracing::warn!("SENTRY_DSN is invalid. Sentry reporting is off.");
        None
    });
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(service)
}

async fn serve(args: Args) -> anyhow::Result<()> {
    let manifest_yaml = std::fs::read_to_string(&args.manifest)?;
    let startup_state = match args.startup_state.as_deref() {
        Some(path) => Some(load_startup_state(path)?),
        None => None,
    };
    let dated_card = match (args.dated_card_fixture, args.dated_card_config.as_deref()) {
        (true, None) => Some(camera_media_store::DatedCardConfig::default()),
        (false, Some(path)) => Some(load_dated_card_config(path)?),
        (false, None) => None,
        (true, Some(_)) => unreachable!("clap conflicts_with prevents both dated-card flags"),
    };
    let config = Config {
        instance_id: args.instance_id,
        profile: args.profile,
        connection: args.connection,
        manifest_yaml,
        media_root: args.media_root,
        command_bind: args.command_bind,
        liveview_bind: args.liveview_bind,
        event_bind: args.event_bind,
        knock_bind: args.knock_bind,
        pcss_init_fails: args.pcss_init_fails,
        pcss_shutter_enqueue_count: args.pcss_shutter_enqueue_count,
        control_bind: args.control_bind,
        liveview_dir: args.liveview_dir,
        state_callback: args.state_callback,
    };

    let mut server = Server::bind_with_options(
        config,
        camera_sim_service::SimulationOptions {
            liveview_fixtures: args.liveview_fixtures,
            pcss_reusable_queue: args.pcss_reusable_queue,
            dated_card,
        },
    )
    .await?;
    if let Some(fps) = args.liveview_fps {
        server.set_liveview_fps(fps)?;
        tracing::info!(fps, "continuous live-view pacing configured");
    }
    if let (Some(bind), Some(scenario)) = (args.ble_bind, args.ble_scenario.as_deref()) {
        server
            .enable_ble_socket(bind, scenario, args.ble_allow_non_loopback)
            .await
            .map_err(|e| anyhow::anyhow!("BLE socket {}: {e}", scenario.display()))?;
        tracing::info!(ble = ?server.ble_addr_opt(), scenario = %scenario.display(), "BLE socket listening");
    }
    if let Some(overlay) = startup_state.as_ref() {
        let applied = server
            .apply_startup_state(overlay)
            .await
            .map_err(|e| anyhow::anyhow!("startup state rejected: {e}"))?;
        tracing::info!(
            props = applied.props,
            phase = applied.phase,
            session_open = applied.session_open,
            camera_initiated_transfer_active = applied.camera_initiated_transfer_active,
            liveview_fixture = overlay.liveview_fixture.as_deref(),
            "startup state applied"
        );
    }
    tracing::info!(command = %server.command_addr(), control = %server.control_addr(), "ptpsim listening");

    let (tx, rx) = tokio::sync::oneshot::channel();
    // SIGTERM / Ctrl-C -> shutdown.
    tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        tracing::info!("shutdown signal received");
        let _ = tx.send(());
    });

    server.run(rx).await;
    tracing::info!("stopped");
    Ok(())
}

fn parse_liveview_fixture(value: &str) -> Result<(String, PathBuf), String> {
    let (id, directory) = value
        .split_once('=')
        .filter(|(id, directory)| !id.is_empty() && !directory.is_empty())
        .ok_or_else(|| "expected a live-view fixture as ID=DIR".to_string())?;
    Ok((id.to_string(), PathBuf::from(directory)))
}

fn load_startup_state(path: &std::path::Path) -> anyhow::Result<StateOverlay> {
    let raw = std::fs::read_to_string(path)?;
    serde_yaml::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("parse startup state {}: {e}", path.display()))
}

fn load_dated_card_config(
    path: &std::path::Path,
) -> anyhow::Result<camera_media_store::DatedCardConfig> {
    let raw = std::fs::read_to_string(path)?;
    let parsed: DatedCardFixtureConfig = serde_yaml::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("parse dated card config {}: {e}", path.display()))?;
    parsed
        .into_store_config()
        .map_err(|e| anyhow::anyhow!("invalid dated card config {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: [&str; 5] = [
        "camera-sim-service",
        "--manifest",
        "m.yaml",
        "--media-root",
        "card",
    ];

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(REQUIRED.iter().chain(extra))
    }

    #[test]
    fn liveview_fps_flag_accepts_positive_rates() {
        assert!(parse(&["--liveview-fps", "60"]).is_ok());
        for invalid in ["0", "-1", "1001"] {
            assert!(parse(&["--liveview-fps", invalid]).is_err());
        }
    }

    #[test]
    fn liveview_fixture_flag_accepts_repeated_id_and_directory_pairs() {
        let args = parse(&[
            "--liveview-fixture",
            "narrow=fixtures/narrow",
            "--liveview-fixture",
            "wide=fixtures/wide",
        ])
        .unwrap();
        assert_eq!(
            args.liveview_fixtures,
            vec![
                ("narrow".into(), "fixtures/narrow".into()),
                ("wide".into(), "fixtures/wide".into()),
            ],
        );
        for malformed in ["fixtures/wide", "=fixtures/wide", "wide="] {
            assert!(parse(&["--liveview-fixture", malformed]).is_err());
        }
    }

    #[test]
    fn ble_flags_are_both_or_neither() {
        let none = parse(&[]).expect("no BLE flags");
        assert!(none.ble_bind.is_none() && none.ble_scenario.is_none());
        let both = parse(&["--ble-bind", "127.0.0.1:55750", "--ble-scenario", "s.yaml"])
            .expect("both BLE flags");
        assert_eq!(both.ble_bind, Some("127.0.0.1:55750".parse().unwrap()));
        assert!(parse(&["--ble-bind", "127.0.0.1:55750"]).is_err());
        assert!(parse(&["--ble-scenario", "s.yaml"]).is_err());
    }

    #[test]
    fn ble_non_loopback_opt_in_needs_the_ble_flags() {
        assert!(!parse(&[]).unwrap().ble_allow_non_loopback);
        assert!(parse(&["--ble-allow-non-loopback"]).is_err());
        let opted = parse(&[
            "--ble-bind",
            "0.0.0.0:55750",
            "--ble-scenario",
            "s.yaml",
            "--ble-allow-non-loopback",
        ])
        .expect("opt-in with both BLE flags");
        assert!(opted.ble_allow_non_loopback);
    }

    #[test]
    fn dated_card_flags_are_opt_in_and_mutually_exclusive() {
        let default = parse(&[]).expect("default flags");
        assert!(!default.dated_card_fixture && default.dated_card_config.is_none());
        let preset = parse(&["--dated-card-fixture"]).expect("default dated card flag");
        assert!(preset.dated_card_fixture && preset.dated_card_config.is_none());
        let custom = parse(&["--dated-card-config", "card.yaml"]).expect("dated card config");
        assert!(!custom.dated_card_fixture && custom.dated_card_config == Some("card.yaml".into()));
        assert!(parse(&["--dated-card-fixture", "--dated-card-config", "card.yaml"]).is_err());
    }
}
