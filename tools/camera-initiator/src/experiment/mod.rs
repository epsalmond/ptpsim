use std::collections::BTreeSet;
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

mod capture;
mod compare;

pub use capture::{capture_read, validate_connection};
pub use compare::compare;

pub const CATALOG_JSON: &str =
    include_str!("../../../../packages/camera-config-data/camera-experiment-plans-v1.json");
const CATALOG_SCHEMA: &str = "camera-experiment-plans/v1";
const RUN_SCHEMA: &str = "camera-experiment-run/v1";
const OK: u16 = ptp_core::codes::resp::OK;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    schema: String,
    plans: Vec<Plan>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: String,
    pub title: String,
    pub manufacturer: String,
    pub model: String,
    pub model_id: String,
    pub firmware: Option<String>,
    pub transport: Transport,
    pub connection: String,
    pub mode: String,
    pub ceremony: Ceremony,
    pub camera_screen: String,
    pub guidance: Vec<String>,
    pub steps: Vec<Step>,
    pub sources: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ceremony {
    pub mechanism: String,
    pub activity_id: Option<String>,
    pub activity_version: Option<u32>,
    pub framing: Framing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Ptpip,
    Usb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Framing {
    Compressed,
    Usb,
    Transaction,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub step_id: String,
    pub phase: Phase,
    pub kind: StepKind,
    pub operation_code: Option<u16>,
    pub parameter_code: Option<u16>,
    pub expected_response_code: u16,
    pub expected_shape: Shape,
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Connect,
    Before,
    Changed,
    Restored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepKind {
    Connection,
    Read,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Shape {
    SessionOpen,
    DeviceInfo,
    ApertureDescriptor,
    Uint16Le,
    PropertyDescriptorList,
    PropertyRecordStream,
}

pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let catalog: Catalog =
            serde_json::from_str(CATALOG_JSON).expect("embedded experiment catalog");
        catalog.validate().expect("reviewed experiment steps");
        catalog
    })
}

impl Catalog {
    pub fn plans(&self) -> &[Plan] {
        &self.plans
    }

    pub fn plan(&self, id: &str) -> Result<&Plan> {
        self.plans
            .iter()
            .find(|plan| plan.id == id)
            .with_context(|| format!("unknown experiment plan '{id}'"))
    }

    fn validate(&self) -> Result<()> {
        if self.schema != CATALOG_SCHEMA || self.plans.is_empty() {
            bail!("unsupported or empty experiment catalog");
        }
        let mut ids = BTreeSet::new();
        for plan in &self.plans {
            if !valid_id(&plan.id)
                || !valid_id(&plan.model_id)
                || !ids.insert(&plan.id)
                || plan.steps.len() < 2
            {
                bail!(
                    "invalid or repeated plan ID or missing steps: '{}'",
                    plan.id
                );
            }
            let ceremony = &plan.ceremony;
            let valid_ceremony = if plan.connection == "usb-passthrough" {
                ceremony.mechanism == "daemon-attached"
                    && ceremony.activity_id.is_none()
                    && ceremony.activity_version.is_none()
                    && ceremony.framing == Framing::Transaction
            } else {
                ceremony.activity_id.is_some()
                    && ceremony.activity_version.is_some()
                    && ceremony.framing != Framing::Transaction
            };
            if !valid_ceremony {
                bail!("invalid connection ceremony for '{}'", plan.id);
            }
            let mut previous = Phase::Connect;
            let mut steps = BTreeSet::new();
            for (index, step) in plan.steps.iter().enumerate() {
                if !valid_id(&step.step_id)
                    || !steps.insert(&step.step_id)
                    || step.phase < previous
                    || step.expected_response_code != OK
                {
                    bail!("invalid step '{}' in '{}'", step.step_id, plan.id);
                }
                if index == 0 {
                    if step.phase != Phase::Connect
                        || step.step_id != "connect"
                        || step.kind != StepKind::Connection
                        || step.expected_shape != Shape::SessionOpen
                        || step.operation_code.is_some()
                        || step.parameter_code.is_some()
                        || step.optional
                    {
                        bail!("'{}' must start with the connection result", plan.id);
                    }
                } else {
                    read_request(plan, step)?;
                }
                previous = step.phase;
            }
            if plan.steps.iter().any(|step| {
                step.optional
                    && !matches!(
                        step.expected_shape,
                        Shape::ApertureDescriptor | Shape::PropertyDescriptorList
                    )
            }) {
                bail!(
                    "'{}' has an optional step outside the descriptor reads",
                    plan.id
                );
            }
            let phases = plan
                .steps
                .iter()
                .filter(|step| step.expected_shape == Shape::Uint16Le)
                .map(|step| step.phase)
                .collect::<Vec<_>>();
            if !phases.is_empty() && phases != [Phase::Before, Phase::Changed, Phase::Restored] {
                bail!(
                    "'{}' requires one aperture measurement per physical phase",
                    plan.id
                );
            }
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.len() <= 80
        && id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn read_request(plan: &Plan, step: &Step) -> Result<(u16, Option<u16>)> {
    use ptp_core::codes::op;
    let request = match (
        plan.transport,
        plan.connection.as_str(),
        plan.mode.as_str(),
        step.expected_shape,
    ) {
        (Transport::Ptpip, "wireless-tether", "shooting/stills", Shape::DeviceInfo)
        | (Transport::Ptpip, "legacy-app", "photo-viewer", Shape::DeviceInfo)
        | (Transport::Usb, "usb", "tether-auto", Shape::DeviceInfo)
        | (Transport::Usb, "usb-passthrough", "image-transfer", Shape::DeviceInfo) => {
            (op::GET_DEVICE_INFO, None)
        }
        (Transport::Ptpip, "wireless-tether", "shooting/stills", Shape::ApertureDescriptor) => {
            (op::GET_DEVICE_PROP_DESC, Some(0x5007))
        }
        (Transport::Ptpip, "wireless-tether", "shooting/stills", Shape::Uint16Le) => {
            (op::GET_DEVICE_PROP_VALUE, Some(0x5007))
        }
        (Transport::Ptpip, "app", "shooting/stills", Shape::PropertyDescriptorList) => {
            (0x902b, None)
        }
        (Transport::Ptpip, "app", "shooting/stills", Shape::PropertyRecordStream)
        | (Transport::Ptpip, "legacy-app", "photo-viewer", Shape::PropertyRecordStream) => {
            (op::GET_DEVICE_PROP_VALUE, Some(0xd212))
        }
        _ => bail!("read shape is outside the reviewed connection and mode"),
    };
    if step.kind != StepKind::Read
        || step.phase == Phase::Connect
        || step.operation_code != Some(request.0)
        || step.parameter_code != request.1
    {
        bail!(
            "request '{}' is outside the reviewed allowlist",
            step.step_id
        );
    }
    Ok(request)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Camera,
    Simulator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub kind: TargetKind,
    pub manufacturer: String,
    pub model: String,
    pub firmware: Option<String>,
    pub transport: Transport,
    pub connection: String,
    pub mode: String,
}

impl Target {
    pub fn reference(plan: &Plan, kind: TargetKind) -> Self {
        Self {
            kind,
            manufacturer: plan.manufacturer.clone(),
            model: plan.model.clone(),
            firmware: plan.firmware.clone(),
            transport: plan.transport,
            connection: plan.connection.clone(),
            mode: plan.mode.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    schema: String,
    pub plan_id: String,
    pub run_id: String,
    pub target: Target,
    pub end: RunEnd,
    pub cleanup_succeeded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_source: Option<FirmwareSource>,
    #[serde(default)]
    pub restoration_pending: bool,
    pub measurements: Vec<Measurement>,
    #[serde(default)]
    pub annotations: Vec<Annotation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FirmwareSource {
    Operator,
    SimulatorManifest,
    SimulatorFixture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunEnd {
    Complete,
    Interrupted,
    SessionFailed,
}

impl Run {
    pub fn new(plan: &Plan, run_id: String, target: Target) -> Result<Self> {
        let run = Self {
            schema: RUN_SCHEMA.into(),
            plan_id: plan.id.clone(),
            run_id,
            target,
            end: RunEnd::Interrupted,
            cleanup_succeeded: None,
            firmware_source: None,
            restoration_pending: false,
            measurements: Vec::with_capacity(plan.steps.len()),
            annotations: Vec::new(),
        };
        run.validate(plan)?;
        Ok(run)
    }

    pub fn validate(&self, plan: &Plan) -> Result<()> {
        if self.schema != RUN_SCHEMA || self.plan_id != plan.id || !valid_id(&self.run_id) {
            bail!("unsupported experiment run schema, plan, or run ID");
        }
        if self.target.transport != plan.transport
            || self.target.connection != plan.connection
            || self.target.mode != plan.mode
            || !valid_scope_label(&self.target.manufacturer)
            || !valid_scope_label(&self.target.model)
            || self
                .target
                .firmware
                .as_deref()
                .is_some_and(|firmware| !valid_scope_label(firmware))
        {
            bail!("run scope does not match the plan connection and mode");
        }
        if self.firmware_source.is_some_and(|source| {
            self.target.firmware.is_none()
                || (source == FirmwareSource::Operator) != (self.target.kind == TargetKind::Camera)
        }) {
            bail!("firmware source does not match the target or reported version");
        }
        let opener = &plan.steps[0];
        let connected = self
            .measurements
            .first()
            .is_some_and(|row| row.step_id == opener.step_id && row.succeeds(opener));
        if self.end == RunEnd::Complete
            && (!connected
                || self.restoration_pending
                || self.measurements.len() != plan.steps.len())
        {
            bail!("a completed run requires every step and no pending restoration");
        }
        if self.cleanup_succeeded.is_some() && !connected {
            bail!("cleanup results require an open session");
        }
        let mut steps = plan.steps.iter();
        for measurement in &self.measurements {
            let step = steps
                .find(|step| step.step_id == measurement.step_id)
                .with_context(|| {
                    format!(
                        "unknown, repeated, or out-of-order step '{}'",
                        measurement.step_id
                    )
                })?;
            measurement.validate(step)?;
            if step.kind == StepKind::Read && measurement.status != Status::Missing && !connected {
                bail!("'{}' requires a successful connection", step.step_id);
            }
        }
        let mut annotations = BTreeSet::new();
        for annotation in &self.annotations {
            let known_step = plan
                .steps
                .iter()
                .any(|step| step.step_id == annotation.step_id);
            if !known_step
                || !valid_id(&annotation.prompt_id)
                || !valid_id(&annotation.observer_id)
                || !annotations.insert((
                    &annotation.step_id,
                    &annotation.prompt_id,
                    &annotation.observer_id,
                ))
            {
                bail!(
                    "invalid or repeated human observation for '{}'",
                    annotation.step_id
                );
            }
        }
        Ok(())
    }
}

fn valid_scope_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 80 && !value.chars().any(char::is_control)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub step_id: String,
    pub status: Status,
    pub response_code: Option<u16>,
    pub shape: Option<Shape>,
    pub value: Option<u16>,
    pub transaction_id: Option<u32>,
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptp_device_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Observed,
    Missing,
    Malformed,
    TransportError,
    IdentityMismatch,
}

impl Measurement {
    pub fn new(step: &Step, status: Status) -> Self {
        Self {
            step_id: step.step_id.clone(),
            status,
            response_code: None,
            shape: None,
            value: None,
            transaction_id: None,
            elapsed_ms: None,
            ptp_device_version: None,
        }
    }

    pub fn observed(
        step: &Step,
        response_code: u16,
        shape: Option<Shape>,
        value: Option<u16>,
    ) -> Self {
        Self {
            response_code: Some(response_code),
            shape,
            value,
            ..Self::new(step, Status::Observed)
        }
    }

    pub fn succeeds(&self, step: &Step) -> bool {
        self.status == Status::Observed
            && self.response_code == Some(step.expected_response_code)
            && self.shape == Some(step.expected_shape)
    }

    fn validate(&self, step: &Step) -> Result<()> {
        let valid = match self.status {
            Status::Observed => self.response_code.is_some_and(|code| {
                if code == OK {
                    self.shape == Some(step.expected_shape)
                        && self.value.is_some() == (step.expected_shape == Shape::Uint16Le)
                } else {
                    self.shape.is_none() && self.value.is_none()
                }
            }),
            Status::Malformed | Status::IdentityMismatch => {
                self.response_code == Some(OK) && self.shape.is_none() && self.value.is_none()
            }
            Status::Missing | Status::TransportError => {
                self.response_code.is_none() && self.shape.is_none() && self.value.is_none()
            }
        };
        if !valid
            || self.ptp_device_version.as_deref().is_some_and(|version| {
                self.shape != Some(Shape::DeviceInfo) || !valid_ptp_device_version(version)
            })
        {
            bail!("invalid measurement for '{}'", step.step_id);
        }
        Ok(())
    }
}

/// Retain dotted numeric versions without copying an arbitrary camera string
/// into a shareable result. DeviceInfo does not establish camera firmware.
pub fn reduced_ptp_device_version(raw: &str) -> Option<String> {
    let version = raw.trim();
    valid_ptp_device_version(version).then(|| version.to_owned())
}

fn valid_ptp_device_version(version: &str) -> bool {
    version.len() <= 16
        && version.contains('.')
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Annotation {
    pub step_id: String,
    pub prompt_id: String,
    pub observer_id: String,
    pub source: AnnotationSource,
    pub answer: Answer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AnnotationSource {
    CameraScreen,
    PhysicalControl,
    LocalPhotoReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Answer {
    Yes,
    No,
    Unsure,
    Skipped,
}
