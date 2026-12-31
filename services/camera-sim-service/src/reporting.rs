use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use sentry::integrations::{
    backtrace::{AttachStacktraceIntegration, ProcessStacktraceIntegration},
    contexts::ContextIntegration,
    panic::PanicIntegration,
    tracing::ErrorLayer,
};
use sentry::protocol::{Context as EventContext, Event, Exception, Frame, Mechanism, TemplateInfo};
use sentry::transports::UreqHttpTransportOptions;
use sentry::{Client, ClientOptions, Hub, Level, Transport, TransportFactory, TransportOptions};
use tracing::level_filters::LevelFilter;
use tracing::{Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Filter, Layer};
use tracing_subscriber::registry::LookupSpan;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const REPORT_INTERVAL: Duration = Duration::from_secs(60);
const SITES_PER_INTERVAL: usize = 4;

pub struct Reporting(Arc<Client>);

impl Reporting {
    pub fn init() -> Option<Self> {
        let dsn = std::env::var("SENTRY_DSN").ok()?.trim().parse().ok()?;
        let mut options = ClientOptions::new()
            .default_integrations(false)
            .add_integration(AttachStacktraceIntegration)
            .add_integration(ContextIntegration::new().add_os(false).add_device(false))
            .add_integration(ProcessStacktraceIntegration)
            .transport(HttpTransport)
            .transport_channel_capacity(2 * SITES_PER_INTERVAL)
            .shutdown_timeout(SHUTDOWN_TIMEOUT)
            .send_default_pii(false)
            .attach_stacktrace(true)
            .before_send(sanitize_event);
        options.dsn = Some(dsn);

        // Bind on the main thread so Tokio workers inherit the client.
        let client = Arc::new(Client::from(sentry::apply_defaults(options)));
        Hub::main().bind_client(Some(client.clone()));
        install_panic_hook();
        Some(Self(client))
    }
}

impl Drop for Reporting {
    fn drop(&mut self) {
        // Transport shutdown can join a worker still blocked in network I/O.
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let client = self.0.clone();
        let (done, wait) = mpsc::channel();
        if std::thread::Builder::new()
            .spawn(move || {
                client.close(Some(deadline.saturating_duration_since(Instant::now())));
                let _ = done.send(());
            })
            .is_ok()
        {
            let _ = wait.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
}

struct HttpTransport;

impl TransportFactory for HttpTransport {
    fn create_transport_with_options(&self, options: TransportOptions) -> Arc<dyn Transport> {
        // Embedded WebPKI roots work in the minimal runtime image.
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(SHUTDOWN_TIMEOUT))
            .max_redirects(0)
            .build()
            .new_agent();
        Arc::new(
            UreqHttpTransportOptions::from(options)
                .with_agent(agent)
                .build(),
        )
    }
}

fn install_panic_hook() {
    let limit = ReportLimit::default();
    let integration = PanicIntegration::new();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let site = info
            .location()
            .map(|location| (location.file(), location.line()));
        if limit.allow(site) {
            let mut event = integration.event_from_panic_info(info);
            event.template = site.map(|(file, line)| TemplateInfo {
                filename: basename(file),
                lineno: Some(u64::from(line)),
                ..Default::default()
            });
            // The SDK's default hook flushes on the panicking thread.
            sentry::capture_event(event);
        }
        previous(info);
    }));
}

pub fn error_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    ErrorLayer::new().with_filter(ReportLimit::default())
}

#[derive(Default)]
struct ReportLimit(Mutex<Vec<ReportedSite>>);

struct ReportedSite {
    file: String,
    line: u32,
    time: Instant,
}

impl ReportLimit {
    fn allow(&self, site: Option<(&str, u32)>) -> bool {
        let (file, line) = site.unwrap_or_default();
        let Ok(mut sites) = self.0.try_lock() else {
            return false;
        };
        let now = Instant::now();
        sites.retain(|site| now.duration_since(site.time) < REPORT_INTERVAL);
        if sites.len() >= SITES_PER_INTERVAL
            || sites
                .iter()
                .any(|site| site.file == file && site.line == line)
        {
            return false;
        }
        sites.push(ReportedSite {
            file: file.to_owned(),
            line,
            time: now,
        });
        true
    }
}

impl<S: Subscriber> Filter<S> for ReportLimit {
    fn enabled(&self, metadata: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        metadata.is_event() && *metadata.level() == tracing::Level::ERROR
    }

    // Without a hint, tracing enables every TRACE and DEBUG call site process-wide.
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::ERROR)
    }

    fn event_enabled(&self, event: &tracing::Event<'_>, _: &Context<'_, S>) -> bool {
        let metadata = event.metadata();
        self.allow(metadata.file().zip(metadata.line()))
    }
}

fn sanitize_event(mut event: Event<'static>) -> Option<Event<'static>> {
    let (kind, description) = match event.level {
        Level::Fatal => ("panic", "Rust panic"),
        Level::Error => ("tracing", "Rust error event"),
        _ => return None,
    };
    let stacktrace = event
        .exception
        .iter_mut()
        .rev()
        .find_map(|exception| exception.stacktrace.take())
        .or_else(|| {
            event
                .threads
                .iter_mut()
                .find_map(|thread| thread.stacktrace.take())
        })
        .map(|mut trace| {
            for frame in &mut trace.frames {
                *frame = Frame {
                    function: frame.function.take(),
                    module: frame.module.take(),
                    filename: frame.filename.as_deref().and_then(basename),
                    lineno: frame.lineno,
                    colno: frame.colno,
                    in_app: frame.in_app,
                    ..Default::default()
                };
            }
            trace.registers.clear();
            trace
        });
    // The tracing integration derives this context from call-site metadata.
    let template = event.template.take().or_else(|| {
        let EventContext::Other(location) = event.contexts.get("Rust Tracing Location")? else {
            return None;
        };
        Some(TemplateInfo {
            filename: location
                .get("file")
                .and_then(|file| file.as_str())
                .and_then(basename),
            lineno: location.get("line").and_then(|line| line.as_u64()),
            ..Default::default()
        })
    });
    // Only copy diagnostic metadata. Messages, fields and panic values can contain payloads.
    event.contexts.retain(|key, _| key == "rust");
    Some(Event {
        event_id: event.event_id,
        timestamp: event.timestamp,
        level: event.level,
        platform: event.platform,
        environment: event.environment,
        release: event.release,
        contexts: event.contexts,
        sdk: event.sdk,
        template,
        exception: vec![Exception {
            ty: kind.into(),
            value: Some(description.into()),
            stacktrace,
            mechanism: Some(Mechanism {
                ty: kind.into(),
                handled: Some(kind == "tracing"),
                ..Default::default()
            }),
            ..Default::default()
        }]
        .into(),
        ..Default::default()
    })
}

fn basename(file: &str) -> Option<String> {
    Path::new(file).file_name()?.to_str().map(str::to_owned)
}
