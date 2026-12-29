//! JSON/YAML configuration and status shapes for the opt-in dated card fixture.
//! Shared by `camera-sim-service` and `camera-simctl`.

use camera_media_store::dated_card::{
    DEFAULT_BASELINE_PAIRS, DEFAULT_CAPTURE_INTERVAL_SECS, DEFAULT_CARD_ID, DEFAULT_FIRST_NUMBER,
    DEFAULT_START_CAPTURE_DATE, DEFAULT_STORAGE_ID,
};
use camera_media_store::{
    DatedCardConfig, DatedCardShutterFiles, DatedCardShutterPlan, DatedCardSnapshot,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DATED_CARD_FIXTURE_SCHEMA: &str = "ptpsim-dated-card-fixture/v1";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DatedCardShutterFilesSpec {
    #[default]
    Pair,
    JpegOnly,
    Missing,
}

impl From<DatedCardShutterFilesSpec> for DatedCardShutterFiles {
    fn from(value: DatedCardShutterFilesSpec) -> Self {
        match value {
            DatedCardShutterFilesSpec::Pair => Self::Pair,
            DatedCardShutterFilesSpec::JpegOnly => Self::JpegOnly,
            DatedCardShutterFilesSpec::Missing => Self::Missing,
        }
    }
}

impl From<DatedCardShutterFiles> for DatedCardShutterFilesSpec {
    fn from(value: DatedCardShutterFiles) -> Self {
        match value {
            DatedCardShutterFiles::Pair => Self::Pair,
            DatedCardShutterFiles::JpegOnly => Self::JpegOnly,
            DatedCardShutterFiles::Missing => Self::Missing,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatedCardShutterPlanSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_delta_secs: Option<u64>,
    #[serde(default)]
    pub files: DatedCardShutterFilesSpec,
    #[serde(default)]
    pub delay_enumerations: u32,
}

impl From<DatedCardShutterPlanSpec> for DatedCardShutterPlan {
    fn from(value: DatedCardShutterPlanSpec) -> Self {
        Self {
            timestamp_delta_secs: value.timestamp_delta_secs,
            files: value.files.into(),
            delay_enumerations: value.delay_enumerations,
        }
    }
}

impl From<DatedCardShutterPlan> for DatedCardShutterPlanSpec {
    fn from(value: DatedCardShutterPlan) -> Self {
        Self {
            timestamp_delta_secs: value.timestamp_delta_secs,
            files: value.files.into(),
            delay_enumerations: value.delay_enumerations,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatedCardFixtureConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default = "default_card_id")]
    pub card_id: String,
    #[serde(
        default = "default_storage_id",
        deserialize_with = "deserialize_storage_id",
        serialize_with = "serialize_storage_id"
    )]
    pub storage_id: u32,
    #[serde(default = "default_baseline_pairs")]
    pub baseline_pairs: u32,
    #[serde(default = "default_first_number")]
    pub first_number: u32,
    #[serde(default = "default_start_capture_date")]
    pub start_capture_date: String,
    #[serde(default = "default_capture_interval_secs")]
    pub capture_interval_secs: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shutters: Vec<DatedCardShutterPlanSpec>,
}

impl Default for DatedCardFixtureConfig {
    fn default() -> Self {
        Self::from(DatedCardConfig::default())
    }
}

impl DatedCardFixtureConfig {
    pub fn into_store_config(self) -> Result<DatedCardConfig, String> {
        if let Some(schema) = self.schema.as_deref() {
            if schema != DATED_CARD_FIXTURE_SCHEMA {
                return Err(format!(
                    "dated card fixture schema '{schema}' is not supported; expected '{DATED_CARD_FIXTURE_SCHEMA}'"
                ));
            }
        }
        let config = DatedCardConfig {
            card_id: self.card_id,
            storage_id: self.storage_id,
            baseline_pairs: self.baseline_pairs,
            first_number: self.first_number,
            start_capture_date: self.start_capture_date,
            capture_interval_secs: self.capture_interval_secs,
            shutters: self.shutters.into_iter().map(Into::into).collect(),
        };
        config.validate()?;
        Ok(config)
    }
}

impl From<DatedCardConfig> for DatedCardFixtureConfig {
    fn from(value: DatedCardConfig) -> Self {
        Self {
            schema: None,
            card_id: value.card_id,
            storage_id: value.storage_id,
            baseline_pairs: value.baseline_pairs,
            first_number: value.first_number,
            start_capture_date: value.start_capture_date,
            capture_interval_secs: value.capture_interval_secs,
            shutters: value.shutters.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatedCardStatus {
    pub card_id: String,
    pub storage_id: String,
    pub visible_objects: usize,
    pub pending_objects: usize,
    pub captures_completed: u32,
    pub next_number: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_capture_date: Option<String>,
    pub config: DatedCardFixtureConfig,
}

impl From<DatedCardSnapshot> for DatedCardStatus {
    fn from(snapshot: DatedCardSnapshot) -> Self {
        Self {
            card_id: snapshot.card_id,
            storage_id: format!("0x{:08x}", snapshot.storage_id),
            visible_objects: snapshot.visible_objects,
            pending_objects: snapshot.pending_objects,
            captures_completed: snapshot.captures_completed,
            next_number: snapshot.next_number,
            last_capture_date: snapshot.last_capture_date,
            config: snapshot.config.into(),
        }
    }
}

fn default_card_id() -> String {
    DEFAULT_CARD_ID.to_string()
}

fn default_storage_id() -> u32 {
    DEFAULT_STORAGE_ID
}

fn default_baseline_pairs() -> u32 {
    DEFAULT_BASELINE_PAIRS
}

fn default_first_number() -> u32 {
    DEFAULT_FIRST_NUMBER
}

fn default_start_capture_date() -> String {
    DEFAULT_START_CAPTURE_DATE.to_string()
}

fn default_capture_interval_secs() -> u64 {
    DEFAULT_CAPTURE_INTERVAL_SECS
}

fn serialize_storage_id<S: Serializer>(value: &u32, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("0x{value:08x}"))
}

fn deserialize_storage_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawStorageId {
        Number(u32),
        Text(String),
    }

    match RawStorageId::deserialize(deserializer)? {
        RawStorageId::Number(value) => Ok(value),
        RawStorageId::Text(text) => {
            if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).map_err(|_| {
                    serde::de::Error::custom(format!("invalid hex storageId '{text}'"))
                })
            } else {
                text.parse::<u32>()
                    .map_err(|_| serde::de::Error::custom(format!("invalid storageId '{text}'")))
            }
        }
    }
}
