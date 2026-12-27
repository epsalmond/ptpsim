use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use camera_config::{CameraContext, CaptureInterfaceType};
use camera_initiator::experiment::{
    capture_read, catalog, compare, reduced_ptp_device_version, validate_connection, Annotation,
    AnnotationSource, Answer, FirmwareSource, Framing, Measurement, Phase, Plan, Run, RunEnd,
    Shape, Status, Target, TargetKind, CATALOG_JSON,
};
use camera_initiator::{NativePtpTransport, TraceWriter, TransportConfig};
use camera_protocol_ffi::PtpStreamingTransport;
use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{load_store, observation_recorder, Cli, RuntimeParams};

const MAX_ARTIFACT_BYTES: u64 = 256 * 1024;
const MAX_EXPERIMENT_FRAME_BYTES: usize = 64 * 1024;
const CONNECT_DEADLINE: Duration = Duration::from_secs(30);
const CLOSE_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Subcommand)]
pub(super) enum ExperimentCommand {
    /// Print the reviewed, versioned plan catalog without opening a connection.
    Catalog,
    /// Capture the wireless tether experiment over one explicitly selected session.
    Run(CaptureArgs),
    /// Compare a run with reviewed expectations or a saved reference run.
    Compare {
        run: PathBuf,
        #[arg(long)]
        reference: Option<PathBuf>,
    },
    /// Write a copy of a reduced run with an independently attributed answer.
    Annotate {
        run: PathBuf,
        #[arg(long)]
        step: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        observer: String,
        #[arg(long, value_enum)]
        source: AnnotationSource,
        #[arg(long, value_enum)]
        answer: Answer,
    },
    /// Reduce a successful raw-USB inventory report to an experiment run.
    FromUsb {
        report: PathBuf,
        #[arg(long, value_enum)]
        target: TargetKind,
        #[arg(long)]
        confirm_mode: String,
        /// Independently verified camera or simulator fixture firmware.
        #[arg(long)]
        firmware: Option<String>,
    },
}

#[derive(Args)]
pub(super) struct CaptureArgs {
    plan_id: String,
    #[arg(long, value_enum)]
    target: TargetKind,
    /// Exact mode observed on the target before running the experiment.
    #[arg(long)]
    confirm_mode: String,
    /// Independently verified camera firmware or a check against the simulator manifest.
    #[arg(long)]
    firmware: Option<String>,
    /// Prompt for an operator-controlled change and restoration.
    #[arg(long)]
    guide_aperture: bool,
    /// A new directory for the reduced run and local camera observations.
    #[arg(long)]
    output_dir: PathBuf,
}

pub(super) async fn run(cli: &Cli, command: &ExperimentCommand) -> Result<()> {
    match command {
        ExperimentCommand::Catalog => {
            catalog();
            io::stdout().lock().write_all(CATALOG_JSON.as_bytes())?;
        }
        ExperimentCommand::Run(args) => capture(cli, args).await?,
        ExperimentCommand::Compare { run, reference } => {
            let run = read_json(run)?;
            let reference = reference.as_deref().map(read_json).transpose()?;
            print_json(&compare(&run, reference.as_ref())?)?;
        }
        ExperimentCommand::Annotate {
            run,
            step,
            prompt,
            observer,
            source,
            answer,
        } => {
            let mut run: Run = read_json(run)?;
            let plan = catalog().plan(&run.plan_id)?;
            run.annotations.push(Annotation {
                step_id: step.clone(),
                prompt_id: prompt.clone(),
                observer_id: observer.clone(),
                source: *source,
                answer: *answer,
            });
            run.validate(plan)?;
            print_json(&run)?;
        }
        ExperimentCommand::FromUsb {
            report,
            target,
            confirm_mode,
            firmware,
        } => {
            let run = reduce_usb(
                read_json(report)?,
                *target,
                confirm_mode,
                firmware.clone(),
                cli.run_id.clone(),
            )?;
            print_json(&run)?;
        }
    }
    Ok(())
}

async fn capture(cli: &Cli, args: &CaptureArgs) -> Result<()> {
    require_run_id(&cli.run_id)?;
    let plan = catalog().plan(&args.plan_id)?;
    if plan.ceremony.framing == Framing::Transaction {
        bail!("use the daemon-attached session with run_initiator_action_txn for this plan");
    }
    if plan.connection != "wireless-tether" {
        bail!("the CLI can open only the wireless tether experiment; use a retained App session or USB inventory for this plan");
    }
    if cli.connection != plan.connection || args.confirm_mode != plan.mode {
        bail!("select the plan's connection and confirm its mode before the run");
    }
    let camera = cli
        .camera
        .context("experiment run requires an explicit --camera address")?;
    if cli.interface.is_some()
        || cli.usb_bus.is_some()
        || cli.usb_address.is_some()
        || cli.manufacturer_index.is_some()
        || cli.model.is_some()
    {
        bail!("experiment run supports an explicitly selected network target");
    }
    if args.guide_aperture && !std::io::IsTerminal::is_terminal(&io::stdin()) {
        bail!("guided adjustment requires an interactive terminal");
    }
    let store = load_store(cli)?;
    let identity = store.camera_identity();
    let runtime = RuntimeParams::parse(&cli.params)?;
    let (firmware, firmware_source) =
        capture_firmware(args.target, args.firmware.as_deref(), &identity.firmware)?;
    let mut run = Run::new(
        plan,
        cli.run_id.clone(),
        Target {
            kind: args.target,
            manufacturer: identity.manufacturer,
            model: identity.model,
            firmware,
            transport: plan.transport,
            connection: cli.connection.clone(),
            mode: args.confirm_mode.clone(),
        },
    )?;
    run.firmware_source = firmware_source;
    validate_connection(plan, &store, &run.target)?;

    // Simulator results never enter the hardware evidence intake.
    std::fs::create_dir(&args.output_dir).context("create a new experiment output directory")?;
    let trace = if args.target == TargetKind::Camera {
        let recorder = observation_recorder(
            args.output_dir.join("observation.jsonl"),
            run.run_id.clone(),
            CameraContext {
                manufacturer: run.target.manufacturer.clone(),
                model: run.target.model.clone(),
                body_id: cli.body_id.clone(),
                firmware: run
                    .target
                    .firmware
                    .clone()
                    .unwrap_or_else(|| "unknown".into()),
            },
            CaptureInterfaceType::Tcp,
        )?;
        TraceWriter::with_observations(
            cli.trace_format,
            Box::new(io::sink()),
            recorder,
            cli.connection.clone(),
            args.confirm_mode.clone(),
        )
    } else {
        TraceWriter::new(cli.trace_format, Box::new(io::sink()))
    };
    let report = args.output_dir.join("run.json");
    save_run(&report, plan, &run)?;
    let transport = NativePtpTransport::new(
        Arc::clone(&store),
        TransportConfig {
            camera: Some(camera),
            interface: None,
            connection: cli.connection.clone(),
            runtime_scope: runtime.raw_pairs(),
            connect_timeout: Duration::from_millis(cli.connect_timeout_ms).min(CONNECT_DEADLINE),
            max_frame_bytes: cli.max_frame_bytes.min(MAX_EXPERIMENT_FRAME_BYTES),
        },
        Arc::new(trace),
    )?;

    for guidance in &plan.guidance {
        eprintln!("{guidance}");
    }
    let mut opened = false;
    let mut unsynchronized = false;
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            run.end = RunEnd::Interrupted;
            signal.context("listen for Ctrl-C")
        }
        result = async {
            let connection = open_session(transport.as_ref(), plan).await;
            opened = connection.succeeds(&plan.steps[0]);
            run.measurements.push(connection);
            if !opened {
                run.end = RunEnd::SessionFailed;
            }
            save_run(&report, plan, &run)?;
            if opened {
                capture_session(
                    args, plan, &mut run, &report, &store, transport.as_ref(), &mut unsynchronized,
                ).await?;
            }
            Ok::<_, anyhow::Error>(())
        } => result,
    };

    if unsynchronized {
        transport.invalidate_command_session("experiment read was interrupted".into());
    }
    let closed = tokio::time::timeout(CLOSE_DEADLINE, transport.close_session_if_open()).await;
    run.cleanup_succeeded = opened.then_some(!unsynchronized && matches!(closed, Ok(Ok(()))));
    if run.restoration_pending {
        eprintln!("Check and restore the original aperture at the target before continuing.");
    }
    save_run(&report, plan, &run)?;
    eprintln!("Experiment report written to {}", report.display());
    result?;
    if run.end == RunEnd::Interrupted {
        bail!("experiment interrupted");
    }
    if run.end == RunEnd::SessionFailed || run.cleanup_succeeded == Some(false) {
        bail!("an experiment step or session cleanup failed");
    }
    Ok(())
}

fn capture_firmware(
    target: TargetKind,
    declared: Option<&str>,
    manifest: &str,
) -> Result<(Option<String>, Option<FirmwareSource>)> {
    match target {
        TargetKind::Camera => Ok((
            declared.map(str::to_owned),
            declared.map(|_| FirmwareSource::Operator),
        )),
        TargetKind::Simulator => {
            if let Some(declared) = declared.filter(|version| *version != manifest) {
                bail!(
                    "declared simulator firmware {declared} conflicts with loaded manifest firmware {manifest}"
                );
            }
            Ok((
                Some(manifest.to_owned()),
                Some(FirmwareSource::SimulatorManifest),
            ))
        }
    }
}

async fn open_session(transport: &NativePtpTransport, plan: &Plan) -> Measurement {
    let started = Instant::now();
    let opener = &plan.steps[0];
    let mut connection =
        match tokio::time::timeout(CONNECT_DEADLINE, transport.open_command_session()).await {
            Ok(Ok(opened)) => Measurement {
                transaction_id: Some(opened.transaction_id),
                ..Measurement::observed(
                    opener,
                    opened.response_code,
                    (opened.response_code == opener.expected_response_code)
                        .then_some(Shape::SessionOpen),
                    None,
                )
            },
            Ok(Err(error)) => {
                eprintln!("Could not open the experiment session: {error}");
                Measurement::new(opener, Status::TransportError)
            }
            Err(_) => {
                eprintln!("Timed out opening the experiment session");
                Measurement::new(opener, Status::TransportError)
            }
        };
    connection.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    connection
}

async fn capture_session(
    args: &CaptureArgs,
    plan: &Plan,
    run: &mut Run,
    report: &Path,
    store: &camera_protocol_ffi::ConfigStore,
    transport: &NativePtpTransport,
    unsynchronized: &mut bool,
) -> Result<()> {
    let camera = args.target == TargetKind::Camera;
    let mut adjusted = false;
    let mut failed = false;
    let mut original_aperture = None;
    for step in &plan.steps[1..] {
        if step.phase == Phase::Changed && args.guide_aperture && !failed {
            let available = if camera {
                let answer = confirm(
                    "Can you see the original aperture and move its physical control without leaving the current mode?",
                ).await?;
                annotate(run, "connect", "aperture-visible", confirmation(answer));
                answer
            } else {
                confirm("Can you change aperture in the simulator's control interface?").await?
            };
            if available {
                run.restoration_pending = true;
                save_run(report, plan, run)?;
                eprintln!("Record the original setting. If the run stops, restore that setting at the target.");
                adjusted =
                    confirm("Change aperture one step now. Is the adjustment complete?").await?;
                if camera {
                    annotate(
                        run,
                        &step.step_id,
                        "physical-change",
                        confirmation(adjusted),
                    );
                }
            }
        }
        if step.phase == Phase::Restored && run.restoration_pending {
            let restored =
                confirm("Restore the original aperture. Is restoration complete?").await?;
            if camera {
                annotate(
                    run,
                    &step.step_id,
                    "physical-restoration",
                    confirmation(restored),
                );
            }
            if !restored {
                return Ok(());
            }
        }
        let skip = match step.phase {
            Phase::Connect | Phase::Before => failed,
            Phase::Changed => failed || !adjusted,
            Phase::Restored => !run.restoration_pending || *unsynchronized,
        };
        let measurement = if skip {
            Measurement::new(step, Status::Missing)
        } else {
            *unsynchronized = true;
            let value =
                capture_read(&plan.id, &step.step_id, &run.target, store, transport).await?;
            *unsynchronized = value.status == Status::TransportError;
            value
        };
        use ptp_core::codes::resp::{DEVICE_PROP_NOT_SUPPORTED, OPERATION_NOT_SUPPORTED};
        let optional_refusal = step.optional
            && matches!(
                measurement.response_code,
                Some(OPERATION_NOT_SUPPORTED | DEVICE_PROP_NOT_SUPPORTED)
            );
        failed |= measurement.status != Status::Missing
            && !measurement.succeeds(step)
            && !optional_refusal;
        if let Some(value) = measurement.value {
            eprintln!(
                "{} recorded f/{:.2}",
                step.step_id,
                f64::from(value) / 100.0
            );
            if step.phase == Phase::Before {
                original_aperture = Some(value);
            } else if step.phase == Phase::Restored && original_aperture == Some(value) {
                run.restoration_pending = false;
            }
        }
        run.measurements.push(measurement);
        save_run(report, plan, run)?;
    }
    run.end = if failed {
        RunEnd::SessionFailed
    } else if run.restoration_pending {
        RunEnd::Interrupted
    } else {
        RunEnd::Complete
    };
    Ok(())
}

async fn confirm(prompt: &str) -> Result<bool> {
    eprintln!("{prompt} [y/N]");
    let (send, receive) = tokio::sync::oneshot::channel();
    // The CLI can exit on Ctrl-C while this reader waits for a terminal line.
    // A Tokio blocking task could instead hold runtime shutdown open.
    std::thread::Builder::new().spawn(move || {
        let mut answer = String::new();
        let read = io::stdin().read_line(&mut answer).map(|_| answer);
        let _ = send.send(read);
    })?;
    let answer = receive.await??;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn annotate(run: &mut Run, step: &str, prompt: &str, answer: Answer) {
    run.annotations.push(Annotation {
        step_id: step.into(),
        prompt_id: prompt.into(),
        observer_id: "operator".into(),
        source: if prompt == "aperture-visible" {
            AnnotationSource::CameraScreen
        } else {
            AnnotationSource::PhysicalControl
        },
        answer,
    });
}

fn confirmation(answer: bool) -> Answer {
    if answer {
        Answer::Yes
    } else {
        Answer::No
    }
}

fn require_run_id(run_id: &str) -> Result<()> {
    if run_id == "local-initiator" {
        bail!("set an explicit, unique --run-id for experiment results");
    }
    Ok(())
}

// This recognizer reads only fields needed for reduction. The inventory
// report also contains the raw device serial and belongs in local storage.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsbReport {
    schema: String,
    manufacturer: String,
    model: String,
    device_version: String,
}

fn reduce_usb(
    report: UsbReport,
    kind: TargetKind,
    mode: &str,
    firmware: Option<String>,
    run_id: String,
) -> Result<Run> {
    require_run_id(&run_id)?;
    let plan = catalog().plan("fujifilm-usb-device-info-v1")?;
    if report.schema != "camera-initiator-usb-inventory/v1"
        || mode != plan.mode
        || !report.manufacturer.eq_ignore_ascii_case(&plan.manufacturer)
        || report.model.trim() != plan.model
    {
        bail!("USB report does not match the reviewed camera and confirmed USB mode");
    }
    let firmware_source = match (kind, firmware.as_deref()) {
        (TargetKind::Camera, None) => None,
        (TargetKind::Camera, Some(_)) => Some(FirmwareSource::Operator),
        (TargetKind::Simulator, Some(version)) if Some(version) == plan.firmware.as_deref() => {
            Some(FirmwareSource::SimulatorFixture)
        }
        (TargetKind::Simulator, _) => {
            bail!("declare the confirmed USB simulator fixture firmware matching the plan");
        }
    };
    let mut target = Target::reference(plan, kind);
    target.firmware = firmware;
    let mut run = Run::new(plan, run_id, target)?;
    run.end = RunEnd::Complete;
    run.cleanup_succeeded = Some(true);
    run.firmware_source = firmware_source;
    for step in &plan.steps {
        let mut measurement = Measurement::observed(
            step,
            step.expected_response_code,
            Some(step.expected_shape),
            None,
        );
        if step.expected_shape == Shape::DeviceInfo {
            measurement.ptp_device_version = reduced_ptp_device_version(&report.device_version);
        }
        run.measurements.push(measurement);
    }
    Ok(run)
}

fn save_run(path: &Path, plan: &Plan, run: &Run) -> Result<()> {
    run.validate(plan)?;
    let parent = path.parent().context("missing run output directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    write_json(file.as_file_mut(), run)?;
    file.persist(path)?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        bail!("experiment artifact exceeds {MAX_ARTIFACT_BYTES} bytes");
    }
    serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
}

fn print_json(value: &impl Serialize) -> Result<()> {
    write_json(io::stdout().lock(), value)
}

fn write_json(mut output: impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_cli_routes_daemon_attachment_to_the_transaction_session() {
        use clap::Parser;

        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("run");
        let cli = Cli::try_parse_from([
            "camera-initiator",
            "--run-id",
            "daemon-fixture",
            "experiment",
            "run",
            "fujifilm-usb-passthrough-device-info-v1",
            "--target",
            "camera",
            "--confirm-mode",
            "image-transfer",
            "--output-dir",
            output.to_str().unwrap(),
        ])
        .unwrap();
        let super::super::Command::Experiment { command } = &cli.command else {
            panic!("expected an experiment command");
        };
        let error = run(&cli, command).await.unwrap_err().to_string();
        assert!(error.contains("daemon-attached session with run_initiator_action_txn"));
        assert!(!output.exists());
    }

    #[test]
    fn checks_the_native_simulator_manifest_firmware_declaration() {
        let store = camera_protocol_ffi::ConfigStore::from_tiers(
            include_str!("../../../packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml").into(),
            Some(include_str!("../../../packages/camera-config-data/fuji/fuji.yaml").into()),
            vec![],
        )
        .unwrap();
        let firmware = store.camera_identity().firmware;
        assert!(capture_firmware(TargetKind::Simulator, Some("2.10"), &firmware).is_err());
        for declared in [Some(firmware.as_str()), None] {
            assert_eq!(
                capture_firmware(TargetKind::Simulator, declared, &firmware).unwrap(),
                (
                    Some(firmware.clone()),
                    Some(FirmwareSource::SimulatorManifest)
                )
            );
        }
        assert_eq!(
            capture_firmware(TargetKind::Camera, Some("2.10"), &firmware).unwrap(),
            (Some("2.10".into()), Some(FirmwareSource::Operator))
        );
        assert_eq!(
            capture_firmware(TargetKind::Camera, None, &firmware).unwrap(),
            (None, None)
        );
    }

    #[test]
    fn reduces_usb_inventory_without_retaining_private_fields() {
        let report: UsbReport = serde_json::from_value(serde_json::json!({
            "schema": "camera-initiator-usb-inventory/v1",
            "manufacturer": "FUJIFILM",
            "model": "GFX100 II",
            "deviceVersion": "2.30",
            "serialNumber": "OMIT-ME",
        }))
        .unwrap();
        let run = reduce_usb(
            report,
            TargetKind::Camera,
            "tether-auto",
            None,
            "usb-camera".into(),
        )
        .unwrap();
        let result = serde_json::to_string(&run).unwrap();
        assert!(!result.contains("OMIT-ME"));
        assert_eq!(run.target.firmware, None);
        assert_eq!(run.firmware_source, None);
        assert_eq!(
            run.measurements[1].ptp_device_version.as_deref(),
            Some("2.30")
        );
        assert_eq!(compare(&run, None).unwrap().score.same, 2);
    }

    #[test]
    fn separates_usb_firmware_scope_from_device_info_version() {
        let report = || UsbReport {
            schema: "camera-initiator-usb-inventory/v1".into(),
            manufacturer: "FUJIFILM".into(),
            model: "GFX100 II".into(),
            device_version: "2.10".into(),
        };
        let reduce = |kind, firmware: Option<&str>| {
            reduce_usb(
                report(),
                kind,
                "tether-auto",
                firmware.map(str::to_owned),
                "test-run".into(),
            )
        };
        let camera = reduce(TargetKind::Camera, Some("2.30")).unwrap();
        assert_eq!(camera.target.firmware.as_deref(), Some("2.30"));
        assert_eq!(camera.firmware_source, Some(FirmwareSource::Operator));
        assert_eq!(
            camera.measurements[1].ptp_device_version.as_deref(),
            Some("2.10")
        );
        assert!(reduce(TargetKind::Simulator, None).is_err());
        assert!(reduce(TargetKind::Simulator, Some("2.10")).is_err());
        let simulator = reduce(TargetKind::Simulator, Some("2.30")).unwrap();
        assert_eq!(
            simulator.firmware_source,
            Some(FirmwareSource::SimulatorFixture)
        );
        assert_eq!(
            simulator.measurements[1].ptp_device_version.as_deref(),
            Some("2.10")
        );
    }
}
