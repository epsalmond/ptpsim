use std::collections::{BTreeMap, BTreeSet};

use camera_config::{parse_hex_code, CameraManifest};
use ptp_core::dataset::PropValue;
use serde::{Deserialize, Serialize};

use crate::state::{CameraState, Phase};

const STARTUP_STATE_SCHEMA: &str = "ptpsim-startup-state/v1";
const STATE_OVERLAY_SCHEMA: &str = "ptpsim-state-overlay/v1";

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateOverlay {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(
        default,
        alias = "sessionOpen",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_open: Option<bool>,
    #[serde(
        default,
        alias = "cameraInitiatedTransferActive",
        skip_serializing_if = "Option::is_none"
    )]
    pub camera_initiated_transfer_active: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub props: BTreeMap<String, serde_json::Value>,
    /// Generic AP-launch refusal state (#357): one-shot latch for ACT_SHORT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ap_act_short_latch: Option<bool>,
    /// Held action term that keeps AP launch refused until cleared (#357).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ap_held_term: Option<bool>,
    /// Bounded auxiliary descriptor budget for #375 (small test budget).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aux_descriptor_budget: Option<u32>,
    /// Reset auxiliary descriptor exhaustion state (#375).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aux_reset: Option<bool>,
    /// Enter (`true`) or leave (`false`) manifest-declared simulator states by
    /// name. An undeclared name rejects the whole overlay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub states: BTreeMap<String, bool>,
    /// Select a configured frame set on the service. The engine has no fixture catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveview_fixture: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct AppliedStateOverlay {
    pub props: usize,
    pub phase: bool,
    pub session_open: bool,
    pub camera_initiated_transfer_active: bool,
    pub ap_act_short_latch: bool,
    pub ap_held_term: bool,
    pub aux_descriptor_budget: bool,
    pub aux_reset: bool,
    /// How many simulator-state entries the overlay set.
    pub states: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub liveview_fixture: bool,
}

impl StateOverlay {
    pub fn validate_context(&self, profile: &str, connection: &str) -> Result<(), String> {
        if let Some(schema) = self.schema.as_deref() {
            if schema != STARTUP_STATE_SCHEMA && schema != STATE_OVERLAY_SCHEMA {
                return Err(format!(
                    "state overlay schema '{schema}' is not supported; expected '{STARTUP_STATE_SCHEMA}' or '{STATE_OVERLAY_SCHEMA}'"
                ));
            }
        }
        if let Some(expected) = self.profile.as_deref() {
            if expected != profile {
                return Err(format!(
                    "startup state profile '{expected}' does not match running profile '{profile}'"
                ));
            }
        }
        if let Some(expected) = self.connection.as_deref() {
            if expected != connection {
                return Err(format!(
                    "startup state connection '{expected}' does not match running connection '{connection}'"
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn apply_overlay(
    manifest: &CameraManifest,
    state: &mut CameraState,
    camera_initiated_transfer_active: &mut bool,
    active_states: &mut BTreeSet<String>,
    overlay: &StateOverlay,
) -> Result<AppliedStateOverlay, String> {
    let staged = StagedOverlay::from_overlay(manifest, overlay)?;

    if let Some(phase) = staged.phase {
        state.phase = phase;
        state.active_mode = None;
        state.reset_gates();
    }
    if let Some(session_open) = staged.session_open {
        state.session_open = session_open;
    }
    if let Some(active) = staged.camera_initiated_transfer_active {
        *camera_initiated_transfer_active = active;
    }
    for (code, value) in staged.props {
        state.props.insert(code, value);
    }
    for (name, active) in staged.states {
        if active {
            active_states.insert(name);
        } else {
            active_states.remove(&name);
        }
    }

    Ok(staged.applied)
}

struct StagedOverlay {
    phase: Option<Phase>,
    session_open: Option<bool>,
    camera_initiated_transfer_active: Option<bool>,
    props: Vec<(u16, PropValue)>,
    states: Vec<(String, bool)>,
    applied: AppliedStateOverlay,
}

impl StagedOverlay {
    fn from_overlay(manifest: &CameraManifest, overlay: &StateOverlay) -> Result<Self, String> {
        let phase = match overlay.phase.as_deref() {
            Some(phase) => Some(
                Phase::from_state_name(phase)
                    .ok_or_else(|| format!("unknown phase '{phase}' in state overlay"))?,
            ),
            None => None,
        };
        let mut props = Vec::with_capacity(overlay.props.len());
        for (code_key, raw) in &overlay.props {
            let code = parse_hex_code(code_key)
                .ok_or_else(|| format!("invalid property code '{code_key}' in state overlay"))?;
            let prop = manifest
                .property(code)
                .ok_or_else(|| format!("property '{code_key}' is not in the loaded manifest"))?;
            let value = prop_value_from_json(prop.ptype.as_deref(), raw)
                .map_err(|e| format!("property '{code_key}': {e}"))?;
            props.push((code, value));
        }
        let mut states = Vec::with_capacity(overlay.states.len());
        for (name, active) in &overlay.states {
            if !manifest.states.contains_key(name) {
                return Err(unknown_state_error(manifest, name));
            }
            states.push((name.clone(), *active));
        }

        Ok(Self {
            phase,
            session_open: overlay.session_open,
            camera_initiated_transfer_active: overlay.camera_initiated_transfer_active,
            applied: AppliedStateOverlay {
                props: props.len(),
                phase: phase.is_some(),
                session_open: overlay.session_open.is_some(),
                camera_initiated_transfer_active: overlay
                    .camera_initiated_transfer_active
                    .is_some(),
                ap_act_short_latch: overlay.ap_act_short_latch.is_some(),
                ap_held_term: overlay.ap_held_term.is_some(),
                aux_descriptor_budget: overlay.aux_descriptor_budget.is_some(),
                aux_reset: overlay.aux_reset.is_some(),
                states: states.len(),
                liveview_fixture: false,
            },
            props,
            states,
        })
    }
}

fn unknown_state_error(manifest: &CameraManifest, name: &str) -> String {
    if manifest.states.is_empty() {
        return format!(
            "unknown state '{name}' in state overlay; no states are declared in the loaded manifest"
        );
    }
    let declared: Vec<&str> = manifest.states.keys().map(String::as_str).collect();
    format!(
        "unknown state '{name}' in state overlay; declared states: {}",
        declared.join(", ")
    )
}

fn prop_value_from_json(
    prop_type: Option<&str>,
    value: &serde_json::Value,
) -> Result<PropValue, String> {
    match prop_type {
        Some("i8") => {
            checked_numeric(value, i8::MIN as i128, i8::MAX as i128).map(|v| PropValue::I8(v as i8))
        }
        Some("i16") => checked_numeric(value, i16::MIN as i128, i16::MAX as i128)
            .map(|v| PropValue::I16(v as i16)),
        Some("i32") => checked_numeric(value, i32::MIN as i128, i32::MAX as i128)
            .map(|v| PropValue::I32(v as i32)),
        Some("i64") => checked_numeric(value, i64::MIN as i128, i64::MAX as i128)
            .map(|v| PropValue::I64(v as i64)),
        Some("u8") => checked_numeric(value, 0, u8::MAX as i128).map(|v| PropValue::U8(v as u8)),
        Some("u16") | None => {
            checked_numeric(value, 0, u16::MAX as i128).map(|v| PropValue::U16(v as u16))
        }
        Some("u32") => {
            checked_numeric(value, 0, u32::MAX as i128).map(|v| PropValue::U32(v as u32))
        }
        Some("u64") => {
            checked_numeric(value, 0, u64::MAX as i128).map(|v| PropValue::U64(v as u64))
        }
        Some("str") => value
            .as_str()
            .map(|s| PropValue::Str(s.to_string()))
            .ok_or_else(|| "expected string value".to_string()),
        Some(other) => Err(format!("unsupported property type '{other}'")),
    }
}

fn checked_numeric(value: &serde_json::Value, min: i128, max: i128) -> Result<i128, String> {
    let raw = match value {
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .ok_or_else(|| format!("number {n} is outside supported range"))?,
        serde_json::Value::String(s) => parse_numeric_string(s)?,
        _ => return Err("expected numeric value".to_string()),
    };
    if raw < min || raw > max {
        Err(format!("value {raw} is outside {min}..={max}"))
    } else {
        Ok(raw)
    }
}

fn parse_numeric_string(value: &str) -> Result<i128, String> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        i128::from_str_radix(hex, 16).map_err(|e| format!("invalid hex number '{value}': {e}"))
    } else {
        value
            .parse::<i128>()
            .map_err(|e| format!("invalid number '{value}': {e}"))
    }
}
