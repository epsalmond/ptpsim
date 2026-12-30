mod experiment_cli;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::net::IpAddr;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use camera_config::{
    direct_epistemic, no_loss, ActionOutcome, BundleHeader, CameraContext, CaptureClock,
    CaptureContext, CaptureInterface, CaptureInterfaceType, ClientContext, ClockType, ClockUnit,
    ObservationRecorder, Redaction, RedactionMethod,
};
use camera_initiator::capability::{
    run_capability_verification, CandidateLedger, CapabilityOptions, CapabilityPlan,
};
use camera_initiator::{
    format_ptp_error, into_ptp_anyhow, normalize_cli_error, prepare_action_request,
    prepare_session_plan, resolve_reestablishment_checkpoint, run_probe_plan, run_session_plan,
    validate_ptp_entry, validate_session_artifact_paths, NativePtpTransport,
    NativeSessionLifecycle, PreparedSessionPlan, ProbePlan, SessionPlan, SessionRunOptions,
    StepFailure, StepFailureError, StreamingFileSink, TraceFormat, TraceWriter, TransportConfig,
};
use camera_protocol_ffi::{
    parse_action_verb, run_initiator_action, run_initiator_action_to_sink, run_mode_entry,
    run_mode_reestablishment_exit, run_streaming_action, ActionArgument,
    ActionCatalogParameterKind, ActionInitiatorParameter, ActionValue, ActionVerb, ConfigStore,
    ConnectionActivityEvent, ConnectionActivityObserver, ObjectTransferStrategy, PtpDataOutput,
    PtpDataOutputSink, PtpDataOutputSinkError, PtpExecutionOutcome, PtpExecutorTransport,
    PtpRuntimeValue, PtpStreamingTransport, StepObserver, StepReport,
};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};

#[derive(Parser)]
#[command(
    name = "camera-initiator",
    about = "Drive a camera through the shared PTP engine"
)]
struct Cli {
    /// Camera IPv4/IPv6 address. Omit only when the manifest defaults to broadcast discovery.
    #[arg(long)]
    camera: Option<IpAddr>,
    /// IPv4 interface for subnet-directed broadcast discovery. Defaults to the default route.
    #[arg(long)]
    interface: Option<String>,
    /// Body manifest YAML.
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Optional manufacturer-tier YAML.
    #[arg(long)]
    manufacturer: Option<PathBuf>,
    /// Manufacturer index required for raw USB establishment.
    #[arg(long)]
    manufacturer_index: Option<PathBuf>,
    /// Explicit model key in the manufacturer index.
    #[arg(long)]
    model: Option<String>,
    /// Explicit USB bus identifier reported by the operating system.
    #[arg(long)]
    usb_bus: Option<String>,
    /// Explicit USB address on that bus (1..127).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=127))]
    usb_address: Option<u8>,
    /// Firmware overlays, applied in command-line order.
    #[arg(long)]
    overlay: Vec<PathBuf>,
    #[arg(long, default_value = "app")]
    connection: String,
    /// Runtime binding as KEY=VALUE. Numeric executor values accept decimal or 0x hex.
    #[arg(long = "param")]
    params: Vec<String>,
    /// Trace path, or '-' for stdout.
    #[arg(long, default_value = "-")]
    trace: String,
    #[arg(long, value_enum, default_value_t = TraceFormat::Jsonl)]
    trace_format: TraceFormat,
    /// Canonical camera-observation/v1 JSONL bundle path.
    #[arg(long, default_value = "camera-observation.jsonl")]
    observation: PathBuf,
    /// Stable run identifier used by the observation bundle.
    #[arg(long, default_value = "local-initiator")]
    run_id: String,
    /// Sanitized stable pseudonym for the physical camera body.
    #[arg(long, default_value = "sanitized-body")]
    body_id: String,
    #[arg(long, default_value_t = 10_000)]
    connect_timeout_ms: u64,
    #[arg(long, default_value_t = 120_000)]
    handoff_timeout_ms: u64,
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    max_frame_bytes: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect, capture, or compare a reviewed camera experiment.
    Experiment {
        #[command(subcommand)]
        command: experiment_cli::ExperimentCommand,
    },
    /// Read and retain the complete advertised DeviceInfo inventory through raw USB.
    UsbInventory {
        /// New directory for the DeviceInfo payload and inventory report.
        #[arg(long)]
        output_dir: PathBuf,
    },
    /// Execute a current-session mode entry.
    Entry {
        #[arg(long)]
        to: String,
        #[arg(long)]
        from: Option<String>,
    },
    /// Enter a cold source mode, exit it, wait for external establishment, and enter the target.
    Switch {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Execute an exact camelCase manifest action.
    Action {
        action: String,
        /// Execute another ordinary action before closing the same PTP session.
        #[arg(long = "then")]
        then: Vec<String>,
        #[arg(long, conflicts_with = "payload_dir")]
        payload_out: Option<PathBuf>,
        #[arg(long, conflicts_with = "payload_out")]
        payload_dir: Option<PathBuf>,
        #[arg(long)]
        expected_bytes: Option<u64>,
    },
    /// Execute a strict runtime PCSS capability and bulk probe plan.
    Probe {
        /// Runtime probe-plan YAML. It is not manifest input.
        #[arg(long)]
        plan: PathBuf,
        /// New directory for retained payloads and the machine-readable report.
        #[arg(long)]
        output_dir: PathBuf,
    },
    /// Observe static candidate capabilities. All results remain unverified.
    VerifyCapabilities {
        #[arg(long)]
        candidates: PathBuf,
        #[arg(long)]
        output_dir: PathBuf,
        /// Optional strict known-shape request plan.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Permit exploration of a ledger whose source model is unknown.
        #[arg(long)]
        allow_unknown_model: bool,
        /// Authorize explicitly planned writes or actions.
        #[arg(long)]
        allow_control: bool,
        /// Operator claim about the camera's current mode. Does not enter the mode.
        #[arg(long)]
        scope_mode: Option<String>,
    },
    /// Execute a strict retained-session plan.
    Session {
        /// Strict camera-initiator-session/v1 YAML plan.
        #[arg(long)]
        plan: PathBuf,
        /// New directory for retained payloads and the machine-readable report.
        #[arg(long)]
        output_dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Command::Experiment { command } = &cli.command {
        return experiment_cli::run(&cli, command).await;
    }
    if matches!(cli.command, Command::UsbInventory { .. }) {
        return run_cli_usb_inventory(&cli).await;
    }
    let has_usb_cli = cli.usb_bus.is_some()
        || cli.usb_address.is_some()
        || cli.manufacturer_index.is_some()
        || cli.model.is_some();
    if has_usb_cli {
        if matches!(cli.command, Command::Session { .. }) {
            return run_cli_usb_session(&cli).await;
        }
        bail!("USB selection and manufacturer-index options require usb-inventory or session")
    }
    let store = load_store(&cli)?;
    let params = RuntimeParams::parse(&cli.params)?;
    let prepared_session = prepare_cli_session(&cli, &store)?;
    let prepared_capabilities = prepare_cli_capabilities(&cli, &store)?;
    let observation_mode = match &cli.command {
        Command::Entry { to, .. } | Command::Switch { to, .. } => to.clone(),
        Command::Action { action, .. } => parse_action_verb(action.clone())
            .and_then(|verb| store.action(cli.connection.clone(), verb))
            .map(|action| action.mode)
            .unwrap_or_else(|| "unknown".into()),
        Command::Probe { .. } => "probe".into(),
        Command::VerifyCapabilities { scope_mode, .. } => {
            scope_mode.clone().unwrap_or_else(|| "unspecified".into())
        }
        Command::Session { .. } => "session".into(),
        Command::UsbInventory { .. } | Command::Experiment { .. } => {
            unreachable!("specialized command")
        }
    };
    let trace = Arc::new(TraceWriter::with_observations(
        cli.trace_format,
        trace_output(&cli.trace)?,
        initiator_observation_recorder(&cli, &store)?,
        cli.connection.clone(),
        observation_mode,
    ));
    let transport = NativePtpTransport::new(
        Arc::clone(&store),
        TransportConfig {
            camera: cli.camera,
            interface: cli.interface.clone(),
            connection: cli.connection.clone(),
            runtime_scope: params.raw_pairs(),
            connect_timeout: Duration::from_millis(cli.connect_timeout_ms),
            max_frame_bytes: cli.max_frame_bytes,
        },
        Arc::clone(&trace),
    )?;
    let observer: Arc<dyn StepObserver> = Arc::new(TraceStepObserver {
        trace: Arc::clone(&trace),
    });
    let activity_observer: Arc<dyn ConnectionActivityObserver> = Arc::new(TraceActivityObserver {
        trace: Arc::clone(&trace),
    });

    let observed_action = match &cli.command {
        Command::Action { action, .. } => Some(action.clone()),
        Command::Entry { .. }
        | Command::Switch { .. }
        | Command::Probe { .. }
        | Command::VerifyCapabilities { .. }
        | Command::Session { .. }
        | Command::UsbInventory { .. }
        | Command::Experiment { .. } => None,
    };
    let session_run_id = cli.run_id.clone();
    let session_connection = cli.connection.clone();
    let session_trace_path = cli.trace.clone();
    let session_observation_path = cli.observation.clone();
    let session_handoff_timeout = Duration::from_millis(cli.handoff_timeout_ms);
    let result = match cli.command {
        Command::UsbInventory { .. } | Command::Experiment { .. } => {
            unreachable!("specialized command")
        }
        Command::Entry { to, from } => {
            run_entry(
                &cli.connection,
                Arc::clone(&store),
                Arc::clone(&transport),
                observer,
                activity_observer,
                &params,
                from,
                to,
            )
            .await
        }
        Command::Switch { from, to } => {
            run_switch(
                &cli.connection,
                Arc::clone(&store),
                Arc::clone(&transport),
                observer,
                activity_observer,
                &params,
                from,
                to,
                Duration::from_millis(cli.handoff_timeout_ms),
                Arc::clone(&trace),
            )
            .await
        }
        Command::Action {
            action,
            then,
            payload_out,
            payload_dir,
            expected_bytes,
        } => {
            run_named_action(
                &cli.connection,
                Arc::clone(&store),
                Arc::clone(&transport),
                observer,
                activity_observer,
                &params,
                &action,
                &then,
                payload_out,
                payload_dir,
                expected_bytes,
                Arc::clone(&trace),
            )
            .await
        }
        Command::VerifyCapabilities { .. } => {
            run_capabilities(
                prepared_capabilities.expect("capability command prepared"),
                Arc::clone(&transport),
            )
            .await
        }
        Command::Probe { plan, output_dir } => {
            run_probe(
                Arc::clone(&transport),
                &plan,
                output_dir,
                Arc::clone(&trace),
            )
            .await
        }
        Command::Session {
            plan: _,
            output_dir,
        } => {
            run_session(
                prepared_session.expect("session command was prepared before artifacts"),
                Arc::clone(&store),
                Arc::clone(&transport),
                output_dir,
                session_run_id,
                session_connection,
                session_trace_path,
                session_observation_path,
                session_handoff_timeout,
                &params,
                Arc::clone(&trace),
            )
            .await
        }
    };

    if let Some(action_id) = observed_action {
        trace.action(
            store.action_catalog().revision,
            action_id,
            params
                .raw
                .iter()
                .map(|(name, value)| (name.clone(), Value::String(value.clone())))
                .collect(),
            if result.is_ok() {
                ActionOutcome::Succeeded
            } else {
                ActionOutcome::Failed
            },
        )?;
    }

    let cleanup_warning = transport
        .close_session_if_open()
        .await
        .err()
        .map(|error| error.to_string());
    if let Some(error) = &cleanup_warning {
        eprintln!("cleanup warning: {error}");
    }
    match result {
        Ok(mut detail) => {
            if let (Some(warning), Value::Object(object)) = (cleanup_warning, &mut detail) {
                object.insert("cleanupWarning".into(), Value::String(warning));
            }
            trace.outcome("succeeded", detail)?;
            Ok(())
        }
        Err(error) => {
            let error = normalize_cli_error(error);
            let failure = StepFailure::from_anyhow(&error);
            let detail = failed_outcome_detail(&error, failure.as_ref(), cleanup_warning);
            if let Err(trace_error) = trace.outcome("failed", detail) {
                eprintln!("trace warning: {trace_error}");
            }
            Err(error)
        }
    }
}

fn failed_outcome_detail(
    error: &anyhow::Error,
    failure: Option<&StepFailure>,
    cleanup_warning: Option<String>,
) -> Value {
    let mut detail = serde_json::Map::new();
    detail.insert("error".into(), Value::String(error.to_string()));
    if let Some(failure) = failure {
        detail.insert(
            "failure".into(),
            serde_json::to_value(failure).expect("step failure serializes"),
        );
    }
    detail.insert(
        "cleanupWarning".into(),
        cleanup_warning.map(Value::String).unwrap_or(Value::Null),
    );
    Value::Object(detail)
}

async fn run_cli_usb_inventory(cli: &Cli) -> Result<()> {
    use camera_initiator::usb::{
        load_usb_store, run_usb_inventory, validate_usb_artifact_paths, NativeUsbIo,
        UsbInventoryPlan, UsbInventoryTransport,
    };
    let Command::UsbInventory { output_dir } = &cli.command else {
        unreachable!()
    };
    if cli.camera.is_some() || cli.interface.is_some() || !cli.params.is_empty() {
        bail!("USB inventory does not accept network selection or runtime parameters")
    }
    let index = cli
        .manufacturer_index
        .as_deref()
        .context("usb-inventory requires --manufacturer-index")?;
    let model = cli
        .model
        .as_deref()
        .context("usb-inventory requires --model")?;
    let bus = cli
        .usb_bus
        .as_deref()
        .context("usb-inventory requires --usb-bus")?;
    let address = cli
        .usb_address
        .context("usb-inventory requires --usb-address")?;
    let manifest = required_manifest(cli)?;
    let store = load_usb_store(
        manifest,
        index,
        model,
        cli.manufacturer.as_deref(),
        &cli.overlay,
    )?;
    let plan = UsbInventoryPlan::prepare(&store, model, &cli.connection, cli.max_frame_bytes)?;
    let mut inputs = vec![manifest.to_path_buf(), index.to_path_buf()];
    inputs.extend(cli.manufacturer.iter().cloned());
    inputs.extend(cli.overlay.iter().cloned());
    validate_usb_artifact_paths(&inputs, output_dir, &cli.trace, &cli.observation)?;
    if cli.connect_timeout_ms == 0 {
        bail!("USB transfer timeout must be positive")
    }
    let io = tokio::time::timeout(
        Duration::from_millis(cli.connect_timeout_ms),
        NativeUsbIo::open_selected(bus, address),
    )
    .await
    .context("USB device selection and open timed out")??;
    // Descriptor selection precedes artifact creation and interface claiming.
    camera_initiator::usb::select_usb_interface(
        camera_initiator::usb::UsbInventoryIo::descriptors(&io),
        plan.interface_triple(),
    )?;
    let trace = Arc::new(
        TraceWriter::with_observations(
            cli.trace_format,
            trace_output(&cli.trace)?,
            initiator_observation_recorder(cli, &store)?,
            cli.connection.clone(),
            "inventory".into(),
        )
        .with_ptp_transport(camera_config::PtpTransport::Usb),
    );
    let transport = UsbInventoryTransport::new(
        Box::new(io),
        &plan,
        Duration::from_millis(cli.connect_timeout_ms),
        cli.max_frame_bytes,
        Arc::clone(&trace),
    )?;
    let result = run_usb_inventory(plan, store, transport, Arc::clone(&trace), output_dir).await;
    match result {
        Ok(report) => {
            trace.outcome("succeeded", serde_json::to_value(report)?)?;
            Ok(())
        }
        Err(error) => {
            let error = normalize_cli_error(error);
            let mut detail = serde_json::Map::new();
            detail.insert("error".into(), Value::String(format!("{error:#}")));
            if let Some(failure) = StepFailure::from_anyhow(&error) {
                detail.insert(
                    "failure".into(),
                    serde_json::to_value(failure).expect("step failure serializes"),
                );
            }
            let _ = trace.outcome("failed", Value::Object(detail));
            Err(error)
        }
    }
}

async fn run_cli_usb_session(cli: &Cli) -> Result<()> {
    use camera_initiator::usb::{
        load_usb_session_store, select_usb_interface, validate_usb_artifact_paths, NativeUsbIo,
        UsbInventoryIo, UsbSessionLifecycle, UsbSessionPlan, UsbSessionTransport,
    };
    let Command::Session {
        plan: _,
        output_dir,
    } = &cli.command
    else {
        unreachable!("run_cli_usb_session called for non-session command")
    };
    if cli.camera.is_some() || cli.interface.is_some() {
        bail!("USB session does not accept --camera or --interface network selectors")
    }
    if cli.connect_timeout_ms == 0 {
        bail!("USB transfer timeout must be positive")
    }
    let index = cli
        .manufacturer_index
        .as_deref()
        .context("USB session requires --manufacturer-index")?;
    let model = cli
        .model
        .as_deref()
        .context("USB session requires --model")?;
    let bus = cli
        .usb_bus
        .as_deref()
        .context("USB session requires --usb-bus")?;
    let address = cli
        .usb_address
        .context("USB session requires --usb-address")?;
    let manifest = cli
        .manifest
        .as_deref()
        .context("USB session requires --manifest")?;
    let store = load_usb_session_store(
        manifest,
        index,
        model,
        cli.manufacturer.as_deref(),
        &cli.overlay,
    )?;
    let params = RuntimeParams::parse(&cli.params)?;
    let prepared = prepare_cli_session(cli, &store)?.context("session plan was not prepared")?;
    let usb_plan = UsbSessionPlan::prepare(&store, model, &cli.connection, cli.max_frame_bytes)?;
    let mut inputs = vec![manifest.to_path_buf(), index.to_path_buf()];
    inputs.extend(cli.manufacturer.iter().cloned());
    inputs.extend(cli.overlay.iter().cloned());
    validate_usb_artifact_paths(&inputs, output_dir, &cli.trace, &cli.observation)?;
    let timeout = Duration::from_millis(cli.connect_timeout_ms);
    let io = tokio::time::timeout(timeout, NativeUsbIo::open_selected(bus, address))
        .await
        .context("USB device selection and open timed out")??;
    // Descriptor selection precedes artifact creation and interface claiming.
    select_usb_interface(io.descriptors(), usb_plan.interface_triple())?;
    let trace = Arc::new(
        TraceWriter::with_observations(
            cli.trace_format,
            trace_output(&cli.trace)?,
            initiator_observation_recorder(cli, &store)?,
            cli.connection.clone(),
            "session".into(),
        )
        .with_ptp_transport(camera_config::PtpTransport::Usb),
    );
    let transport = UsbSessionTransport::new(
        Box::new(io),
        &usb_plan,
        timeout,
        cli.max_frame_bytes,
        Arc::clone(&trace),
    )?;
    let lifecycle = UsbSessionLifecycle::new(
        Arc::clone(&store),
        usb_plan,
        Arc::clone(&transport),
        Arc::clone(&trace),
    );
    let report = run_session_plan(
        &prepared,
        Arc::clone(&store),
        lifecycle,
        Arc::clone(&trace),
        SessionRunOptions {
            output_dir: output_dir.clone(),
            run_id: cli.run_id.clone(),
            connection: cli.connection.clone(),
            trace_path: cli.trace.clone(),
            observation_path: cli.observation.clone(),
            runtime_params: params.numeric_values(),
            handoff_timeout: Duration::from_millis(cli.handoff_timeout_ms),
        },
    )
    .await;
    // Safety net: release the interface even if run_session_plan returned early
    // before invoking close_session_if_open(). Cleanup is idempotent and any
    // cleanup warning during a succeeded run is already captured in session-report.json.
    let _ = transport.cleanup().await;
    match report {
        Ok(report) => {
            trace.outcome("succeeded", serde_json::to_value(report)?)?;
            Ok(())
        }
        Err(error) => {
            let error = normalize_cli_error(error);
            let mut detail = serde_json::Map::new();
            detail.insert("error".into(), Value::String(format!("{error:#}")));
            if let Some(failure) = StepFailure::from_anyhow(&error) {
                detail.insert(
                    "failure".into(),
                    serde_json::to_value(failure).expect("step failure serializes"),
                );
            }
            let _ = trace.outcome("failed", Value::Object(detail));
            Err(error)
        }
    }
}

fn prepare_cli_session(cli: &Cli, store: &ConfigStore) -> Result<Option<PreparedSessionPlan>> {
    let Command::Session { plan, output_dir } = &cli.command else {
        return Ok(None);
    };
    let yaml = std::fs::read_to_string(plan)
        .with_context(|| format!("read session plan {}", plan.display()))?;
    let plan_document = SessionPlan::from_yaml(&yaml)?;
    let prepared = prepare_session_plan(plan_document, store, &cli.connection)?;
    validate_session_artifact_paths(plan, output_dir, &cli.trace, &cli.observation)?;
    if output_dir.exists() {
        bail!(
            "session output directory already exists: {}",
            output_dir.display()
        )
    }
    Ok(Some(prepared))
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    prepared: PreparedSessionPlan,
    store: Arc<ConfigStore>,
    transport: Arc<NativePtpTransport>,
    output_dir: PathBuf,
    run_id: String,
    connection: String,
    trace_path: String,
    observation_path: PathBuf,
    handoff_timeout: Duration,
    params: &RuntimeParams,
    trace: Arc<TraceWriter>,
) -> Result<Value> {
    let report = run_session_plan(
        &prepared,
        store,
        NativeSessionLifecycle::new(transport),
        trace,
        SessionRunOptions {
            output_dir,
            run_id,
            connection,
            trace_path,
            observation_path,
            runtime_params: params.numeric_values(),
            handoff_timeout,
        },
    )
    .await?;
    serde_json::to_value(report).context("serialize session report")
}

type PreparedCapabilities = (CandidateLedger, Option<CapabilityPlan>, CapabilityOptions);

fn prepare_cli_capabilities(
    cli: &Cli,
    store: &ConfigStore,
) -> Result<Option<PreparedCapabilities>> {
    let Command::VerifyCapabilities {
        candidates,
        output_dir,
        plan,
        allow_unknown_model,
        allow_control,
        scope_mode,
    } = &cli.command
    else {
        return Ok(None);
    };
    validate_session_artifact_paths(candidates, output_dir, &cli.trace, &cli.observation)?;
    if let Some(path) = plan {
        validate_session_artifact_paths(path, output_dir, &cli.trace, &cli.observation)?;
    }
    if output_dir.exists()
        || cli.observation.exists()
        || (cli.trace != "-" && PathBuf::from(&cli.trace).exists())
    {
        bail!("capability output, observation, and trace paths must be new")
    }
    let ledger = CandidateLedger::from_json(
        &std::fs::read_to_string(candidates).context("read candidate ledger")?,
    )?;
    let plan = plan
        .as_ref()
        .map(|path| {
            CapabilityPlan::from_yaml(
                &std::fs::read_to_string(path).context("read capability plan")?,
                &ledger,
            )
        })
        .transpose()?;
    Ok(Some((
        ledger,
        plan,
        CapabilityOptions {
            selected_model: store.camera_identity().model,
            manifest_firmware: store.camera_identity().firmware,
            connection: cli.connection.clone(),
            scope_mode: scope_mode.clone(),
            allow_unknown_model: *allow_unknown_model,
            allow_control: *allow_control,
            output_dir: output_dir.clone(),
        },
    )))
}

async fn run_capabilities(
    prepared: PreparedCapabilities,
    transport: Arc<NativePtpTransport>,
) -> Result<Value> {
    let (ledger, plan, options) = prepared;
    if let Some(plan) = &plan {
        plan.validate_framing(transport.command_framing())?;
    }
    transport.open_command_session().await?;
    let report = run_capability_verification(
        &ledger,
        plan.as_ref(),
        transport.command_framing(),
        transport,
        options,
    )
    .await?;
    if let Some(error) = &report.error {
        bail!("capability report retained after failure: {error}")
    }
    serde_json::to_value(report).context("serialize capability report")
}

async fn run_probe(
    transport: Arc<NativePtpTransport>,
    plan_path: &PathBuf,
    output_dir: PathBuf,
    trace: Arc<TraceWriter>,
) -> Result<Value> {
    let yaml = std::fs::read_to_string(plan_path)
        .with_context(|| format!("read probe plan {}", plan_path.display()))?;
    let plan = ProbePlan::from_yaml(&yaml)?;
    transport.open_command_session().await?;
    let report = run_probe_plan(
        &plan,
        transport.command_framing(),
        transport,
        trace,
        output_dir,
    )
    .await?;
    serde_json::to_value(report).context("serialize probe report")
}

#[allow(clippy::too_many_arguments)]
async fn run_entry(
    connection: &str,
    store: Arc<ConfigStore>,
    transport: Arc<NativePtpTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    params: &RuntimeParams,
    from: Option<String>,
    to: String,
) -> Result<Value> {
    validate_ptp_entry(&store, connection, from.clone(), to.clone())?;
    transport.open_command_session().await?;
    let raw: Arc<dyn PtpExecutorTransport> = transport;
    let outcome = run_mode_entry(
        store,
        connection.to_string(),
        from,
        to,
        raw,
        observer,
        activity_observer,
        params.numeric_values(),
    )
    .await
    .map_err(into_ptp_anyhow)?;
    Ok(execution_outcome_detail(&outcome))
}

#[allow(clippy::too_many_arguments)]
async fn run_switch(
    connection: &str,
    store: Arc<ConfigStore>,
    transport: Arc<NativePtpTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    params: &RuntimeParams,
    from: String,
    to: String,
    handoff_timeout: Duration,
    trace: Arc<TraceWriter>,
) -> Result<Value> {
    validate_ptp_entry(&store, connection, None, from.clone())?;
    let checkpoint = resolve_reestablishment_checkpoint(&store, connection, &from, &to)?;
    validate_ptp_entry(&store, connection, None, to.clone())?;

    transport.open_command_session().await?;
    let raw: Arc<dyn PtpExecutorTransport> = transport.clone();
    let source_outcome = run_mode_entry(
        Arc::clone(&store),
        connection.to_string(),
        None,
        from.clone(),
        raw.clone(),
        Arc::clone(&observer),
        Arc::clone(&activity_observer),
        params.numeric_values(),
    )
    .await
    .map_err(into_ptp_anyhow)?;
    let frame_bytes = transport.confirm_live_view_frame().await?;
    eprintln!("live view ready ({frame_bytes} byte frame)");

    let source_scope = source_outcome
        .scope
        .into_iter()
        .map(|value| {
            Ok(PtpRuntimeValue {
                key: value.key.clone(),
                value: value
                    .value
                    .as_u64()
                    .with_context(|| format!("mode-entry scope '{}' is not numeric", value.key))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    run_mode_reestablishment_exit(
        Arc::clone(&store),
        connection.to_string(),
        Some(from.clone()),
        to.clone(),
        raw,
        observer,
        activity_observer,
        source_scope,
    )
    .await
    .map_err(into_ptp_anyhow)?;

    trace.checkpoint("externalEstablishment", json!(checkpoint))?;
    eprintln!(
        "external BLE/Wi-Fi establishment required; params={} (waiting up to {}s)",
        serde_json::to_string(&checkpoint)?,
        handoff_timeout.as_secs()
    );

    let deadline = Instant::now() + handoff_timeout;
    while Instant::now() < deadline && transport.endpoint_accepts_tcp().await {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if Instant::now() >= deadline {
        bail!("handoff timed out before the old command endpoint became unavailable")
    }
    transport
        .open_command_session_after_handoff(deadline)
        .await?;
    let raw: Arc<dyn PtpExecutorTransport> = transport;
    let outcome = run_mode_entry(
        store,
        connection.to_string(),
        None,
        to,
        raw,
        Arc::new(TraceStepObserver {
            trace: Arc::clone(&trace),
        }),
        Arc::new(TraceActivityObserver {
            trace: Arc::clone(&trace),
        }),
        params.numeric_values(),
    )
    .await
    .map_err(into_ptp_anyhow)?;
    Ok(execution_outcome_detail(&outcome))
}

#[allow(clippy::too_many_arguments)]
async fn run_named_action(
    connection: &str,
    store: Arc<ConfigStore>,
    transport: Arc<NativePtpTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    params: &RuntimeParams,
    action_name: &str,
    then: &[String],
    payload_out: Option<PathBuf>,
    payload_dir: Option<PathBuf>,
    expected_bytes: Option<u64>,
    trace: Arc<TraceWriter>,
) -> Result<Value> {
    if !then.is_empty() {
        return run_action_sequence(
            connection,
            store,
            transport,
            observer,
            activity_observer,
            params,
            action_name,
            then,
            payload_out,
            payload_dir,
            expected_bytes,
        )
        .await;
    }
    let action = parse_action_verb(action_name.to_string())
        .with_context(|| format!("unknown action '{action_name}'; use exact camelCase"))?;
    let plan = store
        .action(connection.to_string(), action)
        .with_context(|| format!("connection '{connection}' has no action '{action_name}'"))?;
    let action_params = &plan
        .initiator
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("action has no initiator binding"))?
        .params;
    let declared_action_params = action_params
        .iter()
        .map(|parameter| parameter.name.clone())
        .collect();
    params.reject_undeclared_numeric(&declared_action_params)?;
    let request = prepare_action_request(
        &store,
        connection,
        action,
        &plan.mode,
        params.action_arguments(action_params)?,
    )?;
    if action == ActionVerb::ImportObjects && payload_dir.is_none() {
        bail!("importObjects requires --payload-dir")
    }
    let contract = store.object_transfer_contract(connection.to_string());
    let streaming = contract.as_ref().is_some_and(|contract| {
        contract.strategy == ObjectTransferStrategy::WholeObject && contract.read_action == action
    });
    if expected_bytes.is_some() && !streaming {
        bail!("--expected-bytes is valid only for a whole-object streaming action")
    }

    transport.open_command_session().await?;
    if streaming {
        let destination = payload_out.context("whole-object action requires --payload-out")?;
        if payload_dir.is_some() {
            bail!("whole-object action does not accept --payload-dir")
        }
        let sink = Arc::new(StreamingFileSink::new(destination)?);
        let raw: Arc<dyn PtpStreamingTransport> = transport;
        let outcome =
            run_streaming_action(store, request, raw, sink.clone(), expected_bytes).await?;
        trace.complete_streaming_transaction(
            outcome.transaction_id,
            outcome.response_params.clone(),
            sink.payload_metadata().await,
        )?;
        sink.commit().await?;
        return Ok(json!({
            "transactionId": outcome.transaction_id,
            "operation": outcome.operation,
            "payloadBytes": outcome.total_bytes,
            "responseParams": outcome.response_params,
        }));
    }

    let raw: Arc<dyn PtpExecutorTransport> = transport;
    let outcome = if payload_out.is_some() || payload_dir.is_some() {
        let sink: Arc<dyn PtpDataOutputSink> = Arc::new(
            OrdinaryFileSink::new(payload_out, payload_dir)
                .await
                .context("prepare payload destination")?,
        );
        run_initiator_action_to_sink(store, request, raw, observer, activity_observer, sink)
            .await
            .map_err(into_ptp_anyhow)?
    } else {
        run_initiator_action(store, request, raw, observer, activity_observer)
            .await
            .map_err(into_ptp_anyhow)?
    };
    Ok(execution_outcome_detail(&outcome))
}

#[allow(clippy::too_many_arguments)]
async fn run_action_sequence(
    connection: &str,
    store: Arc<ConfigStore>,
    transport: Arc<NativePtpTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    params: &RuntimeParams,
    first: &str,
    then: &[String],
    payload_out: Option<PathBuf>,
    payload_dir: Option<PathBuf>,
    expected_bytes: Option<u64>,
) -> Result<Value> {
    if payload_out.is_some() {
        bail!("a multi-action sequence requires --payload-dir instead of --payload-out")
    }
    if expected_bytes.is_some() {
        bail!("--expected-bytes is not supported for a multi-action sequence")
    }

    let names = std::iter::once(first)
        .chain(then.iter().map(String::as_str))
        .collect::<Vec<_>>();
    let contract = store.object_transfer_contract(connection.to_string());
    let mut actions = Vec::with_capacity(names.len());
    let mut declared_action_params = BTreeSet::new();
    for name in &names {
        let action = parse_action_verb((*name).to_string())
            .with_context(|| format!("unknown action '{name}'; use exact camelCase"))?;
        let plan = store
            .action(connection.to_string(), action)
            .with_context(|| format!("connection '{connection}' has no action '{name}'"))?;
        let action_params = &plan
            .initiator
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("action has no initiator binding"))?
            .params;
        declared_action_params.extend(action_params.iter().map(|parameter| parameter.name.clone()));
        let request = prepare_action_request(
            &store,
            connection,
            action,
            &plan.mode,
            params.action_arguments(action_params)?,
        )?;
        let streaming = contract.as_ref().is_some_and(|contract| {
            contract.strategy == ObjectTransferStrategy::WholeObject
                && contract.read_action == action
        });
        if streaming {
            bail!("whole-object action '{name}' cannot run inside --then sequence")
        }
        if action == ActionVerb::ImportObjects && payload_dir.is_none() {
            bail!("importObjects requires --payload-dir")
        }
        actions.push((action, request));
    }
    params.reject_undeclared_numeric(&declared_action_params)?;

    let sink = if payload_dir.is_some() {
        Some(Arc::new(
            OrdinaryFileSink::new(None, payload_dir)
                .await
                .context("prepare payload directory")?,
        ) as Arc<dyn PtpDataOutputSink>)
    } else {
        None
    };

    transport.open_command_session().await?;
    let mut outcomes = Vec::with_capacity(actions.len());
    let mut live_view_started = false;
    for (index, (name, (action, request))) in
        names.into_iter().zip(actions.iter().cloned()).enumerate()
    {
        let raw: Arc<dyn PtpExecutorTransport> = transport.clone();
        let result = if let Some(sink) = &sink {
            run_initiator_action_to_sink(
                Arc::clone(&store),
                request.clone(),
                raw,
                Arc::clone(&observer),
                Arc::clone(&activity_observer),
                Arc::clone(sink),
            )
            .await
        } else {
            run_initiator_action(
                Arc::clone(&store),
                request,
                raw,
                Arc::clone(&observer),
                Arc::clone(&activity_observer),
            )
            .await
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(primary) => {
                if should_run_requested_stop_cleanup(
                    live_view_started,
                    action,
                    &actions[index + 1..]
                        .iter()
                        .map(|(action, _)| *action)
                        .collect::<Vec<_>>(),
                ) {
                    eprintln!("action '{name}' failed; attempting requested stopLiveView cleanup");
                    let raw: Arc<dyn PtpExecutorTransport> = transport.clone();
                    let cleanup_request = actions[index + 1..]
                        .iter()
                        .find(|(action, _)| *action == ActionVerb::StopLiveView)
                        .map(|(_, request)| request.clone())
                        .expect("requested cleanup action was preflighted");
                    match run_initiator_action(
                        Arc::clone(&store),
                        cleanup_request,
                        raw,
                        Arc::clone(&observer),
                        Arc::clone(&activity_observer),
                    )
                    .await
                    {
                        Ok(_) => eprintln!("stopLiveView cleanup succeeded"),
                        Err(cleanup) => {
                            let message = format!(
                                "action '{name}' failed: {}; best-effort stopLiveView cleanup failed: {}",
                                format_ptp_error(&primary),
                                format_ptp_error(&cleanup),
                            );
                            return match StepFailure::from_ptp_error(&primary) {
                                Some(failure) => Err(anyhow::Error::new(
                                    StepFailureError::with_message(message, failure),
                                )),
                                None => Err(anyhow::anyhow!(message)),
                            };
                        }
                    }
                }
                return Err(into_ptp_anyhow(primary));
            }
        };
        match action {
            ActionVerb::StartLiveView => live_view_started = true,
            ActionVerb::StopLiveView => live_view_started = false,
            _ => {}
        }
        outcomes.push(json!({
            "action": name,
            "outcome": execution_outcome_detail(&outcome),
        }));
    }

    Ok(json!({ "actions": outcomes }))
}

fn should_run_requested_stop_cleanup(
    live_view_started: bool,
    failed_action: ActionVerb,
    remaining_actions: &[ActionVerb],
) -> bool {
    live_view_started
        && failed_action != ActionVerb::StopLiveView
        && remaining_actions.contains(&ActionVerb::StopLiveView)
}

fn required_manifest(cli: &Cli) -> Result<&std::path::Path> {
    cli.manifest.as_deref().context("--manifest is required")
}

fn load_store(cli: &Cli) -> Result<Arc<ConfigStore>> {
    let manifest = required_manifest(cli)?;
    let body = std::fs::read_to_string(manifest)
        .with_context(|| format!("read {}", manifest.display()))?;
    let manufacturer = cli
        .manufacturer
        .as_ref()
        .map(|path| {
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
        })
        .transpose()?;
    let overlays = cli
        .overlay
        .iter()
        .map(|path| {
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    ConfigStore::from_tiers(body, manufacturer, overlays).map_err(Into::into)
}

fn initiator_observation_recorder(cli: &Cli, store: &ConfigStore) -> Result<ObservationRecorder> {
    let identity = store.camera_identity();
    let is_usb_session = matches!(cli.command, Command::Session { .. })
        && (cli.usb_bus.is_some()
            || cli.usb_address.is_some()
            || cli.manufacturer_index.is_some()
            || cli.model.is_some());
    let is_usb = matches!(cli.command, Command::UsbInventory { .. }) || is_usb_session;
    let firmware = if is_usb || matches!(cli.command, Command::VerifyCapabilities { .. }) {
        "unknown".into()
    } else {
        identity.firmware
    };
    observation_recorder(
        cli.observation.clone(),
        cli.run_id.clone(),
        CameraContext {
            manufacturer: identity.manufacturer,
            model: identity.model,
            body_id: cli.body_id.clone(),
            firmware,
        },
        if is_usb {
            CaptureInterfaceType::Usb
        } else {
            CaptureInterfaceType::Tcp
        },
    )
}

fn observation_recorder(
    path: PathBuf,
    run_id: String,
    camera: CameraContext,
    interface_type: CaptureInterfaceType,
) -> Result<ObservationRecorder> {
    let header = BundleHeader {
        schema: camera_config::OBSERVATION_SCHEMA_VERSION.into(),
        run_id,
        record_id: "bundle-header".into(),
        ordinal: 0,
        camera,
        client: ClientContext {
            artifact: "camera-initiator".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            platform: std::env::consts::OS.into(),
        },
        capture: CaptureContext {
            interfaces: vec![CaptureInterface {
                id: "manifest-transport".into(),
                interface_type,
                role: "initiator".into(),
            }],
            clocks: vec![CaptureClock {
                id: "process-monotonic".into(),
                clock_type: ClockType::Monotonic,
                unit: ClockUnit::Milliseconds,
            }],
            clock_mappings: Vec::new(),
            loss: no_loss(),
            redactions: vec![Redaction {
                field: "network.addresses".into(),
                method: RedactionMethod::Removed,
            }],
            tool_versions: BTreeMap::from([(
                "camera-initiator".into(),
                env!("CARGO_PKG_VERSION").into(),
            )]),
            artifacts: Vec::new(),
        },
        epistemic: direct_epistemic(),
    };
    ObservationRecorder::open(Some(path), header)
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn trace_output(path: &str) -> Result<Box<dyn Write + Send>> {
    if path == "-" {
        Ok(Box::new(io::stdout()))
    } else {
        Ok(Box::new(
            File::create(path).with_context(|| format!("create trace {path}"))?,
        ))
    }
}

fn execution_outcome_detail(outcome: &PtpExecutionOutcome) -> Value {
    json!({
        "stepsRun": outcome.steps_run,
        "scope": outcome.scope.iter().map(|entry| {
            let value = match &entry.value {
                ActionValue::U64 { value } => json!(value),
                ActionValue::String { value } => json!(value),
            };
            json!({"key": entry.key, "value": value})
        }).collect::<Vec<_>>(),
        "collections": outcome.collections.iter().map(|value| json!({"key": value.key, "values": value.values})).collect::<Vec<_>>(),
        "outputs": outcome.outputs.iter().map(|value| json!({
            "stepPath": value.step_path,
            "operation": value.operation,
            "transactionId": value.transaction_id,
            "payloadBytes": value.payload.len(),
            "responseParams": value.response_params,
        })).collect::<Vec<_>>(),
    })
}

#[derive(Debug)]
struct RuntimeParams {
    raw: BTreeMap<String, String>,
}

impl RuntimeParams {
    fn parse(values: &[String]) -> Result<Self> {
        let mut raw = BTreeMap::new();
        for value in values {
            let (key, value) = value
                .split_once('=')
                .with_context(|| format!("runtime parameter '{value}' must be KEY=VALUE"))?;
            if key.trim().is_empty() {
                bail!("runtime parameter key must not be empty")
            }
            if raw.insert(key.to_string(), value.to_string()).is_some() {
                bail!("duplicate runtime parameter '{key}'")
            }
        }
        Ok(Self { raw })
    }

    fn raw_pairs(&self) -> Vec<(String, String)> {
        self.raw
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    fn numeric_values(&self) -> Vec<PtpRuntimeValue> {
        self.raw
            .iter()
            .filter_map(|(key, value)| {
                parse_u64(value).map(|value| PtpRuntimeValue {
                    key: key.clone(),
                    value,
                })
            })
            .collect()
    }

    fn action_arguments(
        &self,
        declarations: &[ActionInitiatorParameter],
    ) -> Result<Vec<ActionArgument>> {
        declarations
            .iter()
            .filter_map(|parameter| {
                self.raw
                    .get(&parameter.name)
                    .map(|value| (parameter, value))
            })
            .map(|(parameter, value)| {
                let value = match parameter.kind {
                    ActionCatalogParameterKind::U32 | ActionCatalogParameterKind::U64 => {
                        ActionValue::U64 {
                            value: parse_u64(value).with_context(|| {
                                format!(
                                    "action parameter '{}' must be decimal or 0x hex",
                                    parameter.name
                                )
                            })?,
                        }
                    }
                    ActionCatalogParameterKind::String => ActionValue::String {
                        value: value.clone(),
                    },
                };
                Ok(ActionArgument {
                    name: parameter.name.clone(),
                    value,
                })
            })
            .collect()
    }

    fn reject_undeclared_numeric(&self, declared: &BTreeSet<String>) -> Result<()> {
        if let Some(key) = self
            .raw
            .iter()
            .find(|(key, value)| !declared.contains(key.as_str()) && parse_u64(value).is_some())
            .map(|(key, _)| key)
        {
            bail!("action does not declare numeric --param {key}")
        }
        Ok(())
    }
}

fn parse_u64(value: &str) -> Option<u64> {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map_or_else(
            || value.parse().ok(),
            |hex| u64::from_str_radix(hex, 16).ok(),
        )
}

struct TraceStepObserver {
    trace: Arc<TraceWriter>,
}

impl StepObserver for TraceStepObserver {
    fn on_step(&self, report: StepReport) {
        let _ = self.trace.step(&report);
    }
}

struct TraceActivityObserver {
    trace: Arc<TraceWriter>,
}

impl ConnectionActivityObserver for TraceActivityObserver {
    fn on_activity(&self, event: ConnectionActivityEvent) {
        let _ = self.trace.activity(&event);
    }
}

enum OrdinaryDestination {
    Single(PathBuf),
    Directory(PathBuf),
}

struct OrdinaryFileSink {
    destination: OrdinaryDestination,
    seen: AtomicU64,
}

impl OrdinaryFileSink {
    async fn new(single: Option<PathBuf>, directory: Option<PathBuf>) -> Result<Self> {
        let destination = match (single, directory) {
            (Some(path), None) => OrdinaryDestination::Single(path),
            (None, Some(path)) => {
                tokio::fs::create_dir_all(&path).await?;
                OrdinaryDestination::Directory(path)
            }
            _ => bail!("one payload destination is required"),
        };
        Ok(Self {
            destination,
            seen: AtomicU64::new(0),
        })
    }
}

#[async_trait]
impl PtpDataOutputSink for OrdinaryFileSink {
    async fn write(&self, output: PtpDataOutput) -> Result<(), PtpDataOutputSinkError> {
        if output.payload.is_empty() {
            return Ok(());
        }
        let ordinal = self.seen.fetch_add(1, Ordering::AcqRel);
        let path = match &self.destination {
            OrdinaryDestination::Single(path) if ordinal == 0 => path.clone(),
            OrdinaryDestination::Single(_) => {
                return Err(PtpDataOutputSinkError::Failed {
                    detail: "action produced more than one payload; use --payload-dir".into(),
                })
            }
            OrdinaryDestination::Directory(directory) => directory.join(format!(
                "{ordinal:04}_{}_tid{:08x}.bin",
                sanitize(&output.step_path),
                output.transaction_id
            )),
        };
        tokio::fs::write(&path, output.payload)
            .await
            .map_err(|error| PtpDataOutputSinkError::Failed {
                detail: format!("write {}: {error}", path.display()),
            })
    }
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that belongs to one test. `tempfile` creates it exclusively
    /// under a random name and removes it when the guard drops.
    fn test_root(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("camera-initiator-{label}-"))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn usb_capture_does_not_infer_firmware_from_the_manifest() {
        let temp = test_root("usb-provenance");
        let root = temp.path();
        let observation = root.join("observation.jsonl");
        let store = ConfigStore::from_bundle(
            "schema: camera-config/v1\ncamera: { manufacturer: TESTCO, model: TU1, firmware: '99.99' }\nconnections: {}\n".into(), None,
        ).unwrap();
        assert_eq!(store.camera_identity().firmware, "99.99");
        let cli = Cli::try_parse_from([
            "camera-initiator".into(),
            "--manifest".into(),
            "unused.yaml".into(),
            "--connection".into(),
            "usb".into(),
            "--observation".into(),
            observation.clone().into_os_string(),
            "usb-inventory".into(),
            "--output-dir".into(),
            root.join("inventory").into_os_string(),
        ])
        .unwrap();
        let recorder = initiator_observation_recorder(&cli, &store).unwrap();
        let export: Value = serde_json::from_str(&recorder.export_json(0).unwrap()).unwrap();
        assert_eq!(export["header"]["camera"]["firmware"], "unknown");
        assert_eq!(
            export["header"]["capture"]["interfaces"][0]["interfaceType"],
            "usb"
        );
        camera_config::validate_bundles(&[&std::fs::read_to_string(observation).unwrap()]).unwrap();
    }

    #[test]
    fn parses_numeric_runtime_values_exactly() {
        assert_eq!(parse_u64("42"), Some(42));
        assert_eq!(parse_u64("0x2a"), Some(42));
        assert_eq!(parse_u64(" 42"), None);
        assert_eq!(parse_u64("probe-host"), None);
    }

    #[test]
    fn rejects_duplicate_runtime_keys() {
        let error = RuntimeParams::parse(&["handle=1".into(), "handle=2".into()]).unwrap_err();
        assert!(error.to_string().contains("duplicate"));
    }

    #[test]
    fn action_params_reject_undeclared_numeric_values_but_keep_transport_identity() {
        let params = RuntimeParams::parse(&[
            "terminalName=probe-host".into(),
            "handle=1".into(),
            "unexpected=2".into(),
        ])
        .unwrap();
        let declared = BTreeSet::from(["handle".to_string()]);
        let error = params.reject_undeclared_numeric(&declared).unwrap_err();
        assert!(error.to_string().contains("unexpected"));

        let params =
            RuntimeParams::parse(&["terminalName=probe-host".into(), "handle=1".into()]).unwrap();
        params.reject_undeclared_numeric(&declared).unwrap();
        assert_eq!(
            params
                .action_arguments(&[ActionInitiatorParameter {
                    name: "handle".into(),
                    kind: ActionCatalogParameterKind::U64,
                    required: true,
                }])
                .unwrap()[0]
                .value,
            1_u64
        );
    }

    #[test]
    fn sanitizes_step_paths_for_output_files() {
        assert_eq!(
            sanitize("steps[1].loop.body[2].sendOp"),
            "steps_1__loop_body_2__sendOp"
        );
    }

    #[test]
    fn exact_action_parser_rejects_case_and_separators() {
        assert_eq!(
            parse_action_verb("getObject".into()),
            Some(ActionVerb::GetObject)
        );
        assert!(parse_action_verb("GetObject".into()).is_none());
        assert!(parse_action_verb("get-object".into()).is_none());
    }

    #[test]
    fn parses_address_free_multi_action_probe() {
        let cli = Cli::try_parse_from([
            "camera-initiator",
            "--interface",
            "eth0",
            "--manifest",
            "camera.yaml",
            "--connection",
            "wireless-tether",
            "action",
            "startLiveView",
            "--then",
            "pollLiveView",
            "--then",
            "enumerateObjects",
            "--then",
            "stopLiveView",
            "--payload-dir",
            "payloads",
        ])
        .expect("address-free PCSS CLI parses");

        assert_eq!(cli.camera, None);
        assert_eq!(cli.interface.as_deref(), Some("eth0"));
        match cli.command {
            Command::Action {
                action,
                then,
                payload_dir,
                ..
            } => {
                assert_eq!(action, "startLiveView");
                assert_eq!(then, ["pollLiveView", "enumerateObjects", "stopLiveView"]);
                assert_eq!(payload_dir, Some(PathBuf::from("payloads")));
            }
            _ => panic!("unexpected command variant"),
        }
    }

    #[test]
    fn parses_runtime_pcss_probe_paths() {
        let cli = Cli::try_parse_from([
            "camera-initiator",
            "--manifest",
            "camera.yaml",
            "--connection",
            "wireless-tether",
            "probe",
            "--plan",
            "/tmp/synthetic-plan.yaml",
            "--output-dir",
            "/tmp/synthetic-output",
        ])
        .expect("runtime PCSS probe CLI parses");

        match cli.command {
            Command::Probe { plan, output_dir } => {
                assert_eq!(plan, PathBuf::from("/tmp/synthetic-plan.yaml"));
                assert_eq!(output_dir, PathBuf::from("/tmp/synthetic-output"));
            }
            _ => panic!("unexpected command variant"),
        }
    }

    #[test]
    fn parses_session_command_paths() {
        let cli = Cli::try_parse_from([
            "camera-initiator",
            "--camera",
            "127.0.0.1",
            "--manifest",
            "camera.yaml",
            "session",
            "--plan",
            "session.yaml",
            "--output-dir",
            "session-output",
        ])
        .expect("session CLI parses");

        match cli.command {
            Command::Session { plan, output_dir } => {
                assert_eq!(plan, PathBuf::from("session.yaml"));
                assert_eq!(output_dir, PathBuf::from("session-output"));
            }
            _ => panic!("unexpected command variant"),
        }
    }

    #[test]
    fn invalid_session_plan_creates_no_artifacts() {
        let temp = test_root("invalid-session");
        let root = temp.path();
        let plan = root.join("plan.yaml");
        let output = root.join("output");
        let trace = root.join("trace.jsonl");
        let observation = root.join("observation.jsonl");
        std::fs::write(
            &plan,
            "schema: camera-initiator-session/v1\nsteps: [{ id: bad/path, kind: entry, to: shooting/stills }]\n",
        )
        .unwrap();
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/camera-config-data");
        let cli = Cli::try_parse_from([
            "camera-initiator".into(),
            "--camera".into(),
            "127.0.0.1".into(),
            "--manifest".into(),
            data.join("fuji/gfx100ii/gfx100ii.yaml").into_os_string(),
            "--manufacturer".into(),
            data.join("fuji/fuji.yaml").into_os_string(),
            "--trace".into(),
            trace.clone().into_os_string(),
            "--observation".into(),
            observation.clone().into_os_string(),
            "session".into(),
            "--plan".into(),
            plan.clone().into_os_string(),
            "--output-dir".into(),
            output.clone().into_os_string(),
        ])
        .unwrap();
        let store = load_store(&cli).unwrap();
        assert!(prepare_cli_session(&cli, &store).is_err());
        assert!(!output.exists());
        assert!(!trace.exists());
        assert!(!observation.exists());
    }

    #[test]
    fn sequence_cleanup_only_runs_for_a_requested_trailing_stop() {
        assert!(should_run_requested_stop_cleanup(
            true,
            ActionVerb::PollLiveView,
            &[ActionVerb::EnumerateObjects, ActionVerb::StopLiveView],
        ));
        assert!(!should_run_requested_stop_cleanup(
            false,
            ActionVerb::PollLiveView,
            &[ActionVerb::StopLiveView],
        ));
        assert!(!should_run_requested_stop_cleanup(
            true,
            ActionVerb::StopLiveView,
            &[],
        ));
        assert!(!should_run_requested_stop_cleanup(
            true,
            ActionVerb::PollLiveView,
            &[ActionVerb::EnumerateObjects],
        ));
    }

    #[test]
    fn failed_outcome_detail_carries_optional_step_failure() {
        let plain = anyhow::anyhow!("plain failure");
        let without_failure = failed_outcome_detail(&plain, None, None);
        assert_eq!(without_failure["error"], "plain failure");
        assert!(without_failure.get("failure").is_none());
        assert!(without_failure["cleanupWarning"].is_null());

        let step_error = camera_protocol_ffi::PtpExecutorError::StepFailed {
            step: "steps[0].sendOp".into(),
            kind: camera_protocol_ffi::ExecutorStepFailureKind::ConditionRejected,
            detail: "operation 0x9050 returned 0x2019".into(),
            context: vec![
                camera_protocol_ffi::KeyValue {
                    key: "condition".into(),
                    value: "mediaSlotUnavailable".into(),
                },
                camera_protocol_ffi::KeyValue {
                    key: "slot".into(),
                    value: "1".into(),
                },
            ],
        };
        let wrapped = into_ptp_anyhow(step_error);
        let failure = StepFailure::from_anyhow(&wrapped).expect("extract step failure");
        let with_failure =
            failed_outcome_detail(&wrapped, Some(&failure), Some("close warning".into()));
        assert!(with_failure["error"]
            .as_str()
            .unwrap()
            .contains("ConditionRejected"));
        assert_eq!(with_failure["failure"]["kind"], "ConditionRejected");
        assert_eq!(
            with_failure["failure"]["context"]["condition"],
            "mediaSlotUnavailable"
        );
        assert_eq!(with_failure["failure"]["context"]["slot"], "1");
        assert_eq!(with_failure["cleanupWarning"], "close warning");
    }
}
