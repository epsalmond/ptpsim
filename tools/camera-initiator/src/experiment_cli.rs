use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use camera_config::{CameraContext, CaptureInterfaceType};
use camera_initiator::experiment::{
    capture_read, catalog, compare, validate_connection, Annotation, AnnotationSource, Answer,
    Measurement, Phase, Plan, Run, RunEnd, Shape, Status, Target, TargetKind, Transport,
    CATALOG_JSON,
};
use camera_initiator::{NativePtpTransport, TraceWriter, TransportConfig};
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
        /// Camera firmware independently verified by the operator.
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
    /// Camera firmware independently verified by the operator.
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
    let firmware = match args.target {
        TargetKind::Camera => args.firmware.clone(),
        TargetKind::Simulator => Some(identity.firmware),
    };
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
            _ => Measurement::new(opener, Status::TransportError),
        };
    connection.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    let opened = connection.succeeds(opener);
    run.measurements.push(connection);

    let result = async {
        save_run(&report, plan, &run)?;
        if !opened {
            run.end = RunEnd::SessionFailed;
            return Ok(());
        }
        let mut adjustment_possible = false;
        let mut restoration_pending = false;
        let mut failed = false;
        for step in &plan.steps[1..] {
            if step.phase == Phase::Changed && args.guide_aperture && !failed {
                let observed = if args.target == TargetKind::Camera {
                    let answer = confirm("Can you see the original aperture and move its physical control without leaving the current mode?")?;
                    annotate(&mut run, "connect", "aperture-visible", confirmation(answer));
                    answer
                } else {
                    confirm("Can you change aperture in the simulator's control interface?")?
                };
                if observed {
                    eprintln!("Record the original setting. If the run stops, restore that setting at the camera or simulator before continuing.");
                    restoration_pending = true;
                    adjustment_possible = confirm("Change aperture one step now. Is the adjustment complete?")?;
                    if args.target == TargetKind::Camera {
                        annotate(&mut run, &step.step_id, "physical-change", confirmation(adjustment_possible));
                    }
                }
                save_run(&report, plan, &run)?;
            }
            if step.phase == Phase::Restored && restoration_pending {
                let restored = confirm("Restore the original aperture. Is restoration complete?")?;
                if args.target == TargetKind::Camera {
                    annotate(&mut run, &step.step_id, "physical-restoration", confirmation(restored));
                }
                adjustment_possible &= restored;
                if !restored {
                    run.end = RunEnd::Interrupted;
                    return Ok(());
                }
            }
            let skip = failed || (step.phase > Phase::Before && !adjustment_possible);
            let measurement = if skip {
                Measurement::new(step, Status::Missing)
            } else {
                capture_read(&plan.id, &step.step_id, &run.target, &store, transport.as_ref()).await?
            };
            use ptp_core::codes::resp::{DEVICE_PROP_NOT_SUPPORTED, OPERATION_NOT_SUPPORTED};
            let optional_refusal = step.optional && matches!(
                measurement.response_code,
                Some(OPERATION_NOT_SUPPORTED | DEVICE_PROP_NOT_SUPPORTED)
            );
            failed |= measurement.status != Status::Missing && !measurement.succeeds(step) && !optional_refusal;
            if let Some(value) = measurement.value {
                eprintln!("{} recorded f/{:.2}", step.step_id, f64::from(value) / 100.0);
            }
            run.measurements.push(measurement);
            save_run(&report, plan, &run)?;
        }
        run.end = if failed { RunEnd::SessionFailed } else { RunEnd::Complete };
        Ok::<_, anyhow::Error>(())
    }.await;

    let closed = tokio::time::timeout(CLOSE_DEADLINE, transport.close_session_if_open()).await;
    run.cleanup_succeeded = opened.then_some(matches!(closed, Ok(Ok(()))));
    save_run(&report, plan, &run)?;
    eprintln!("Experiment report written to {}", report.display());
    result?;
    if run.end == RunEnd::SessionFailed || run.cleanup_succeeded == Some(false) {
        bail!("an experiment step or session cleanup failed");
    }
    Ok(())
}

fn confirm(prompt: &str) -> Result<bool> {
    eprintln!("{prompt} [y/N]");
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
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
    let firmware = if kind == TargetKind::Simulator {
        Some(report.device_version)
    } else {
        firmware
    };
    let mut target = Target::reference(plan, kind);
    target.firmware = firmware;
    if target.transport != Transport::Usb
        || (kind == TargetKind::Simulator && target.firmware != plan.firmware)
    {
        bail!("USB simulator report must match the plan firmware");
    }
    let mut run = Run::new(plan, run_id, target)?;
    run.end = RunEnd::Complete;
    run.cleanup_succeeded = Some(true);
    for step in &plan.steps {
        run.measurements.push(Measurement::observed(
            step,
            step.expected_response_code,
            Some(step.expected_shape),
            None,
        ));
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
        assert_eq!(compare(&run, None).unwrap().score.same, 2);
    }
}
