use std::borrow::Cow;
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
pub struct InvalidDsn;

impl Reporting {
    pub fn init() -> Result<Option<Self>, InvalidDsn> {
        let Some(value) = std::env::var_os("SENTRY_DSN") else {
            return Ok(None);
        };
        let value = value.to_str().ok_or(InvalidDsn)?.trim();
        if value.is_empty() {
            return Ok(None);
        }
        let dsn = value.parse().map_err(|_| InvalidDsn)?;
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
        Ok(Some(Self(client)))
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
                abs_path: Some(file.to_owned()),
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
    let (kind, label) = match event.level {
        Level::Fatal => ("panic", "panic"),
        Level::Error => ("tracing", "error"),
        _ => return None,
    };
    let mut stacktrace = event
        .exception
        .iter_mut()
        .rev()
        .find_map(|exception| exception.stacktrace.take())
        .or_else(|| {
            event
                .threads
                .iter_mut()
                .find_map(|thread| thread.stacktrace.take())
        });
    let mut description = format!("Rust {label}");
    let mut fingerprint = None;
    let mut template = None;
    if let Some(source) = SourceLocation::from_event(&event) {
        let frames = stacktrace.as_ref().map_or(&[][..], |trace| &trace.frames);
        let function = source.function(frames);
        let module = source
            .module
            .or_else(|| function.and_then(module_from_function));
        if let Some(filename) = basename(source.file) {
            description = match module {
                Some(module) => format!("{label} in {module} ({filename})"),
                None => format!("{label} in {filename}"),
            };
            template = Some(TemplateInfo {
                filename: Some(filename),
                lineno: source.line,
                ..Default::default()
            });
        }
        if let (Some(module), Some(function)) = (module, function) {
            fingerprint = Some(Cow::Owned(vec![
                Cow::Borrowed(kind),
                Cow::Owned(module.to_owned()),
                Cow::Owned(function.to_owned()),
            ]));
        }
    }
    if let Some(trace) = &mut stacktrace {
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
    }
    // Only copy diagnostic metadata. Messages, fields and panic values can contain payloads.
    event.contexts.retain(|key, _| key == "rust");
    let mut sanitized = Event {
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
            value: Some(description),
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
    };
    if let Some(fingerprint) = fingerprint {
        sanitized.fingerprint = fingerprint;
    }
    Some(sanitized)
}

struct SourceLocation<'a> {
    module: Option<&'a str>,
    file: &'a str,
    line: Option<u64>,
}

impl<'a> SourceLocation<'a> {
    fn from_event(event: &'a Event<'_>) -> Option<Self> {
        if let Some(template) = &event.template {
            return Some(Self {
                module: None,
                file: template.abs_path.as_deref()?,
                line: template.lineno,
            });
        }
        // This SDK context comes from tracing call-site metadata.
        let EventContext::Other(location) = event.contexts.get("Rust Tracing Location")? else {
            return None;
        };
        Some(Self {
            module: location
                .get("module_path")
                .and_then(|module| module.as_str()),
            file: location.get("file")?.as_str()?,
            line: location.get("line").and_then(|line| line.as_u64()),
        })
    }

    fn function<'frame>(&self, frames: &'frame [Frame]) -> Option<&'frame str> {
        let line = self.line?;
        frames.iter().rev().find_map(|frame| {
            let file = frame.abs_path.as_deref()?;
            let source = Path::new(self.file);
            if frame.lineno != Some(line)
                || !(Path::new(file).ends_with(source) || source.ends_with(file))
            {
                return None;
            }
            let function = frame
                .function
                .as_deref()?
                .split("::{closure")
                .next()?
                .split("::{{closure")
                .next()?;
            (!function.starts_with('{') && function != "<unknown>").then_some(function)
        })
    }
}

fn module_from_function(function: &str) -> Option<&str> {
    let (module, _) = function.split("::<").next()?.rsplit_once("::")?;
    // Rust symbols for methods can use the `<module::Type>::method` form.
    let module = match module.strip_prefix('<') {
        Some(implementation) => {
            implementation
                .split(['<', ' ', '>'])
                .next()?
                .rsplit_once("::")?
                .0
        }
        None => module,
    };
    module
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'_'))
        .then_some(module)
}

fn basename(file: &str) -> Option<String> {
    Path::new(file).file_name()?.to_str().map(str::to_owned)
}
