use std::collections::BTreeMap;
use std::fmt;

use camera_protocol_ffi::{ExecutorStepFailureKind, KeyValue, PtpExecutorError, UsbExecutorError};
use serde::Serialize;

/// Stable executor step failure classification carried in traces and reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum StepFailureKind {
    DeadlineExceeded,
    ConditionRejected,
    Other,
}

impl From<ExecutorStepFailureKind> for StepFailureKind {
    fn from(kind: ExecutorStepFailureKind) -> Self {
        match kind {
            ExecutorStepFailureKind::DeadlineExceeded => Self::DeadlineExceeded,
            ExecutorStepFailureKind::ConditionRejected => Self::ConditionRejected,
            ExecutorStepFailureKind::Other => Self::Other,
        }
    }
}

impl fmt::Display for StepFailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DeadlineExceeded => "DeadlineExceeded",
            Self::ConditionRejected => "ConditionRejected",
            Self::Other => "Other",
        })
    }
}

/// Structured executor step failure carried in traces, session reports, and
/// formatted CLI errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepFailure {
    pub step: String,
    pub kind: StepFailureKind,
    pub detail: String,
    pub context: BTreeMap<String, String>,
}

impl StepFailure {
    fn from_parts(
        step: &str,
        kind: ExecutorStepFailureKind,
        detail: &str,
        context: &[KeyValue],
    ) -> Self {
        Self {
            step: step.to_string(),
            kind: kind.into(),
            detail: detail.to_string(),
            context: context
                .iter()
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect(),
        }
    }

    pub fn from_ptp_error(error: &PtpExecutorError) -> Option<Self> {
        match error {
            PtpExecutorError::StepFailed {
                step,
                kind,
                detail,
                context,
            } => Some(Self::from_parts(step, *kind, detail, context)),
            PtpExecutorError::ActionRejected { .. }
            | PtpExecutorError::UnknownPlan { .. }
            | PtpExecutorError::UnsupportedPlan { .. } => None,
        }
    }

    pub fn from_usb_error(error: &UsbExecutorError) -> Option<Self> {
        match error {
            UsbExecutorError::StepFailed {
                step,
                kind,
                detail,
                context,
            } => Some(Self::from_parts(step, *kind, detail, context)),
            UsbExecutorError::UnknownPlan { .. }
            | UsbExecutorError::UnsupportedVerb { .. }
            | UsbExecutorError::Transport { .. } => None,
        }
    }

    pub fn from_anyhow(error: &anyhow::Error) -> Option<Self> {
        for cause in error.chain() {
            if let Some(wrapped) = cause.downcast_ref::<StepFailureError>() {
                return Some(wrapped.failure.clone());
            }
            if let Some(ptp) = cause.downcast_ref::<PtpExecutorError>() {
                if let Some(failure) = Self::from_ptp_error(ptp) {
                    return Some(failure);
                }
            }
            if let Some(usb) = cause.downcast_ref::<UsbExecutorError>() {
                if let Some(failure) = Self::from_usb_error(usb) {
                    return Some(failure);
                }
            }
        }
        None
    }
}

impl fmt::Display for StepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({}", self.step, self.detail, self.kind)?;
        if !self.context.is_empty() {
            f.write_str(": ")?;
            for (index, (key, value)) in self.context.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{key}={value}")?;
            }
        }
        f.write_str(")")
    }
}

/// Error wrapper that preserves a structured [`StepFailure`] across
/// `anyhow::Error` boundaries and formats it with kind and context.
#[derive(Debug, Clone)]
pub struct StepFailureError {
    pub message: String,
    pub failure: StepFailure,
}

impl StepFailureError {
    pub fn new(failure: StepFailure) -> Self {
        let message = failure.to_string();
        Self { message, failure }
    }

    pub fn with_message(message: impl Into<String>, failure: StepFailure) -> Self {
        Self {
            message: message.into(),
            failure,
        }
    }
}

impl fmt::Display for StepFailureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StepFailureError {}

pub fn format_ptp_error(error: &PtpExecutorError) -> String {
    StepFailure::from_ptp_error(error)
        .map(|failure| failure.to_string())
        .unwrap_or_else(|| error.to_string())
}

pub fn into_ptp_anyhow(error: PtpExecutorError) -> anyhow::Error {
    match StepFailure::from_ptp_error(&error) {
        Some(failure) => anyhow::Error::new(StepFailureError::new(failure)),
        None => anyhow::Error::new(error),
    }
}

pub fn into_usb_anyhow(error: UsbExecutorError) -> anyhow::Error {
    match StepFailure::from_usb_error(&error) {
        Some(failure) => anyhow::Error::new(StepFailureError::new(failure)),
        None => anyhow::Error::new(error),
    }
}

pub fn normalize_cli_error(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<StepFailureError>().is_some() {
        return error;
    }
    if let Some(failure) = error
        .downcast_ref::<PtpExecutorError>()
        .and_then(StepFailure::from_ptp_error)
    {
        return anyhow::Error::new(StepFailureError::new(failure));
    }
    if let Some(failure) = error
        .downcast_ref::<UsbExecutorError>()
        .and_then(StepFailure::from_usb_error)
    {
        return anyhow::Error::new(StepFailureError::new(failure));
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: value.into(),
        }
    }

    #[test]
    fn classified_ptp_failure_formats_kind_and_sorted_context() {
        let error = PtpExecutorError::StepFailed {
            step: "steps[0].retry.steps[0].sendOp".into(),
            kind: ExecutorStepFailureKind::ConditionRejected,
            detail: "operation 0x9050 returned 0x2019".into(),
            context: vec![
                kv("operation", "0x9050"),
                kv("response", "0x2019"),
                kv("transactionId", "12"),
                kv("condition", "mediaSlotUnavailable"),
                kv("slot", "1"),
            ],
        };

        let failure = StepFailure::from_ptp_error(&error).expect("classified step failure");
        assert_eq!(failure.kind, StepFailureKind::ConditionRejected);
        assert_eq!(
            failure.to_string(),
            "steps[0].retry.steps[0].sendOp: operation 0x9050 returned 0x2019 (ConditionRejected: condition=mediaSlotUnavailable, operation=0x9050, response=0x2019, slot=1, transactionId=12)"
        );
        assert_eq!(
            serde_json::to_value(&failure).unwrap(),
            json!({
                "step": "steps[0].retry.steps[0].sendOp",
                "kind": "ConditionRejected",
                "detail": "operation 0x9050 returned 0x2019",
                "context": {
                    "condition": "mediaSlotUnavailable",
                    "operation": "0x9050",
                    "response": "0x2019",
                    "slot": "1",
                    "transactionId": "12",
                }
            })
        );
    }

    #[test]
    fn step_failure_without_context_omits_colon() {
        let error = PtpExecutorError::StepFailed {
            step: "steps[0].sendOp".into(),
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            detail: "step deadline exceeded".into(),
            context: Vec::new(),
        };

        let failure = StepFailure::from_ptp_error(&error).expect("deadline step failure");
        assert_eq!(
            failure.to_string(),
            "steps[0].sendOp: step deadline exceeded (DeadlineExceeded)"
        );
    }

    #[test]
    fn non_step_ptp_errors_produce_no_step_failure() {
        let rejected = PtpExecutorError::ActionRejected {
            code: "missingParam".into(),
            detail: "missing handle".into(),
        };
        assert!(StepFailure::from_ptp_error(&rejected).is_none());
        assert_eq!(
            format_ptp_error(&rejected),
            "action invocation rejected (missingParam): missing handle"
        );
    }

    #[test]
    fn extracts_step_failure_from_wrapped_and_usb_errors() {
        let ptp = PtpExecutorError::StepFailed {
            step: "steps[1].sendOp".into(),
            kind: ExecutorStepFailureKind::Other,
            detail: "operation 0x9102 returned 0x2002".into(),
            context: vec![kv("operation", "0x9102"), kv("response", "0x2002")],
        };
        let wrapped = into_ptp_anyhow(ptp).context("outer context");
        let extracted = StepFailure::from_anyhow(&wrapped).expect("extract through anyhow chain");
        assert_eq!(extracted.step, "steps[1].sendOp");
        assert_eq!(extracted.kind, StepFailureKind::Other);
        assert_eq!(
            extracted.context.get("response").map(String::as_str),
            Some("0x2002")
        );

        let usb = UsbExecutorError::StepFailed {
            step: "steps[0].usbClaim".into(),
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            detail: "timed out".into(),
            context: vec![kv("interface", "ptp")],
        };
        let normalized = normalize_cli_error(anyhow::Error::new(usb));
        assert!(normalized.to_string().contains("DeadlineExceeded"));
        assert!(normalized.to_string().contains("interface=ptp"));
        let extracted = StepFailure::from_anyhow(&normalized).expect("extract USB failure");
        assert_eq!(extracted.kind, StepFailureKind::DeadlineExceeded);
    }
}
