//! Opt-in deterministic dated card fixture for still captures and bursts.
//!
//! Kept isolated from the ordinary filesystem-backed `MediaStore::scan` path so
//! static cards and PCSS transfer queues remain unchanged unless a caller opts
//! in.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ptp_core::codes::format;

use crate::{fmt, Entry, EntryBacking, ObjectHandle};

pub const DEFAULT_STORAGE_ID: u32 = 0x0001_0001;
pub const DEFAULT_CARD_ID: &str = "dated-card-1";
pub const DEFAULT_BASELINE_PAIRS: u32 = 2;
pub const DEFAULT_FIRST_NUMBER: u32 = 1;
pub const DEFAULT_START_CAPTURE_DATE: &str = "20260518T114900";
pub const DEFAULT_CAPTURE_INTERVAL_SECS: u64 = 5;
pub const MAX_BASELINE_PAIRS: u32 = 64;
pub const MAX_SHUTTER_PLANS: usize = 64;
pub const MAX_FILE_NUMBER: u32 = 9999;

const BASE_JPEG: &[u8] = include_bytes!("../fixtures/dated-card-base.jpg");
const RAF_PREVIEW_OFFSET: usize = 0x94;
const SECONDS_PER_DAY: u64 = 86_400;
const MAX_PTP_YEAR: i64 = 9999;

/// Which files a successful still release creates on the dated card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DatedCardShutterFiles {
    /// Expose both the numbered JPEG and its RAW sibling.
    #[default]
    Pair,
    /// Expose only the numbered JPEG (missing RAW sibling).
    JpegOnly,
    /// Expose neither file (shutter succeeds without creating a card file).
    Missing,
}

/// Deterministic plan for one successful still release on the dated card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatedCardShutterPlan {
    /// Seconds added to the previous capture timestamp. `None` uses
    /// `capture_interval_secs`; `Some(0)` places two adjacent captures in the
    /// same second.
    pub timestamp_delta_secs: Option<u64>,
    /// Files exposed by this capture.
    pub files: DatedCardShutterFiles,
    /// Number of catalog handle enumerations to keep this capture hidden
    /// before exposing it. `0` exposes it immediately.
    pub delay_enumerations: u32,
}

/// Configuration for the opt-in deterministic dated card fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatedCardConfig {
    pub card_id: String,
    pub storage_id: u32,
    pub baseline_pairs: u32,
    pub first_number: u32,
    pub start_capture_date: String,
    pub capture_interval_secs: u64,
    pub shutters: Vec<DatedCardShutterPlan>,
}

impl Default for DatedCardConfig {
    fn default() -> Self {
        Self {
            card_id: DEFAULT_CARD_ID.to_string(),
            storage_id: DEFAULT_STORAGE_ID,
            baseline_pairs: DEFAULT_BASELINE_PAIRS,
            first_number: DEFAULT_FIRST_NUMBER,
            start_capture_date: DEFAULT_START_CAPTURE_DATE.to_string(),
            capture_interval_secs: DEFAULT_CAPTURE_INTERVAL_SECS,
            shutters: Vec::new(),
        }
    }
}

impl DatedCardConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.card_id.is_empty()
            || self.card_id.len() > 64
            || !self
                .card_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(
                "dated card 'cardId' must be 1..=64 ASCII letters, digits, '-', '_', or '.'"
                    .to_string(),
            );
        }
        if self.storage_id == 0 {
            return Err("dated card 'storageId' must be nonzero".to_string());
        }
        if self.baseline_pairs > MAX_BASELINE_PAIRS {
            return Err(format!(
                "dated card 'baselinePairs' ({}) exceeds maximum {MAX_BASELINE_PAIRS}",
                self.baseline_pairs
            ));
        }
        if self.first_number == 0 || self.first_number > MAX_FILE_NUMBER {
            return Err(format!(
                "dated card 'firstNumber' ({}) must be in 1..={MAX_FILE_NUMBER}",
                self.first_number
            ));
        }
        if self.shutters.len() > MAX_SHUTTER_PLANS {
            return Err(format!(
                "dated card 'shutters' length ({}) exceeds maximum {MAX_SHUTTER_PLANS}",
                self.shutters.len()
            ));
        }
        let max_planned_files = u64::from(self.first_number)
            .saturating_add(u64::from(self.baseline_pairs))
            .saturating_add(self.shutters.len() as u64);
        if max_planned_files > u64::from(MAX_FILE_NUMBER) + 1 {
            return Err(format!(
                "dated card file numbering exceeds DCF limit {MAX_FILE_NUMBER}"
            ));
        }
        let mut ts = parse_ptp_datetime(&self.start_capture_date)?;
        for _ in 1..self.baseline_pairs {
            ts = ts
                .checked_add(self.capture_interval_secs)
                .ok_or_else(|| "dated card baseline timestamps overflow".to_string())?;
            format_ptp_datetime(ts)?;
        }
        let mut has_prior = self.baseline_pairs > 0;
        for plan in &self.shutters {
            let delta = if has_prior {
                plan.timestamp_delta_secs
                    .unwrap_or(self.capture_interval_secs)
            } else {
                plan.timestamp_delta_secs.unwrap_or(0)
            };
            ts = ts
                .checked_add(delta)
                .ok_or_else(|| "dated card shutter timestamps overflow".to_string())?;
            format_ptp_datetime(ts)?;
            has_prior = true;
        }
        Ok(())
    }
}

/// Snapshot of the active dated card scenario for status reporting and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatedCardSnapshot {
    pub card_id: String,
    pub storage_id: u32,
    pub visible_objects: usize,
    pub pending_objects: usize,
    pub captures_completed: u32,
    pub next_number: u32,
    pub last_capture_date: Option<String>,
    pub config: DatedCardConfig,
}

/// Outcome of recording one successful still capture on the dated card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatedCaptureOutcome {
    pub created_handles: Vec<ObjectHandle>,
    pub delayed: bool,
    pub capture_date: String,
}

pub(crate) struct DatedCardState {
    pub(crate) config: DatedCardConfig,
    folder_handle: ObjectHandle,
    next_handle: ObjectHandle,
    next_number: u32,
    last_timestamp: Option<u64>,
    captures_completed: u32,
    shutter_cursor: usize,
}

impl DatedCardState {
    pub(crate) fn build(
        config: DatedCardConfig,
        by_handle: &mut BTreeMap<ObjectHandle, Entry>,
    ) -> Result<Self, String> {
        config.validate()?;
        let start_ts = parse_ptp_datetime(&config.start_capture_date)?;

        by_handle.clear();
        let storage_id = config.storage_id;
        by_handle.insert(
            1,
            Entry {
                handle: 1,
                path: PathBuf::from("DCIM"),
                parent: 0,
                is_dir: true,
                size: 0,
                format: format::ASSOCIATION,
                storage_id,
                capture_date: String::new(),
                hidden_enumerations: 0,
                backing: EntryBacking::Directory,
                preview: OnceLock::new(),
            },
        );
        by_handle.insert(
            2,
            Entry {
                handle: 2,
                path: PathBuf::from("DCIM/100_FUJI"),
                parent: 1,
                is_dir: true,
                size: 0,
                format: format::ASSOCIATION,
                storage_id,
                capture_date: String::new(),
                hidden_enumerations: 0,
                backing: EntryBacking::Directory,
                preview: OnceLock::new(),
            },
        );

        let mut state = Self {
            config,
            folder_handle: 2,
            next_handle: 3,
            next_number: 0,
            last_timestamp: None,
            captures_completed: 0,
            shutter_cursor: 0,
        };
        state.next_number = state.config.first_number;

        for i in 0..state.config.baseline_pairs {
            let ts = start_ts + u64::from(i) * state.config.capture_interval_secs;
            let capture_date = format_ptp_datetime(ts)?;
            let exif_datetime = format_exif_datetime(ts)?;
            state.insert_pair(by_handle, &capture_date, &exif_datetime, 0)?;
            state.last_timestamp = Some(ts);
        }

        Ok(state)
    }

    pub(crate) fn record_still_capture(
        &mut self,
        by_handle: &mut BTreeMap<ObjectHandle, Entry>,
    ) -> Result<DatedCaptureOutcome, String> {
        let plan = self
            .config
            .shutters
            .get(self.shutter_cursor)
            .cloned()
            .unwrap_or_default();

        let ts = match self.last_timestamp {
            Some(prev) => {
                let delta = plan
                    .timestamp_delta_secs
                    .unwrap_or(self.config.capture_interval_secs);
                prev.checked_add(delta)
                    .ok_or_else(|| "dated card timestamp overflow".to_string())?
            }
            None => {
                let start = parse_ptp_datetime(&self.config.start_capture_date)?;
                start
                    .checked_add(plan.timestamp_delta_secs.unwrap_or(0))
                    .ok_or_else(|| "dated card timestamp overflow".to_string())?
            }
        };
        let capture_date = format_ptp_datetime(ts)?;
        let exif_datetime = format_exif_datetime(ts)?;

        // Prepare all entries and validate numbering before mutating any state.
        let mut next_number = self.next_number;
        let mut next_handle = self.next_handle;
        let new_entries = match plan.files {
            DatedCardShutterFiles::Missing => Vec::new(),
            DatedCardShutterFiles::JpegOnly => {
                let shot_number = check_file_number(next_number)?;
                next_number += 1;
                let entry = self.build_object_entry(
                    next_handle,
                    shot_number,
                    "JPG",
                    format::EXIF_JPEG,
                    &capture_date,
                    plan.delay_enumerations,
                    build_dated_jpeg(
                        &self.config.card_id,
                        &format!("DSCF{shot_number:04}.JPG"),
                        &capture_date,
                        &exif_datetime,
                        shot_number,
                    ),
                );
                next_handle = next_handle
                    .checked_add(1)
                    .ok_or_else(|| "dated card object handle overflow".to_string())?;
                vec![entry]
            }
            DatedCardShutterFiles::Pair => {
                let shot_number = check_file_number(next_number)?;
                next_number += 1;
                let jpg_handle = next_handle;
                let raf_handle = jpg_handle
                    .checked_add(1)
                    .ok_or_else(|| "dated card object handle overflow".to_string())?;
                next_handle = raf_handle
                    .checked_add(1)
                    .ok_or_else(|| "dated card object handle overflow".to_string())?;
                let jpg_entry = self.build_object_entry(
                    jpg_handle,
                    shot_number,
                    "JPG",
                    format::EXIF_JPEG,
                    &capture_date,
                    plan.delay_enumerations,
                    build_dated_jpeg(
                        &self.config.card_id,
                        &format!("DSCF{shot_number:04}.JPG"),
                        &capture_date,
                        &exif_datetime,
                        shot_number,
                    ),
                );
                let raf_entry = self.build_object_entry(
                    raf_handle,
                    shot_number,
                    "RAF",
                    fmt::RAF,
                    &capture_date,
                    plan.delay_enumerations,
                    build_dated_raf(
                        &self.config.card_id,
                        &format!("DSCF{shot_number:04}.RAF"),
                        &capture_date,
                        &exif_datetime,
                        shot_number,
                    ),
                );
                vec![jpg_entry, raf_entry]
            }
        };

        let created_handles: Vec<ObjectHandle> = new_entries.iter().map(|e| e.handle).collect();
        self.shutter_cursor = self.shutter_cursor.saturating_add(1);
        self.captures_completed = self.captures_completed.saturating_add(1);
        self.last_timestamp = Some(ts);
        self.next_number = next_number;
        self.next_handle = next_handle;
        for entry in new_entries {
            by_handle.insert(entry.handle, entry);
        }

        Ok(DatedCaptureOutcome {
            delayed: !created_handles.is_empty() && plan.delay_enumerations > 0,
            created_handles,
            capture_date,
        })
    }

    pub(crate) fn snapshot(&self, by_handle: &BTreeMap<ObjectHandle, Entry>) -> DatedCardSnapshot {
        let visible_objects = by_handle
            .values()
            .filter(|e| !e.is_dir && e.hidden_enumerations == 0)
            .count();
        let pending_objects = by_handle
            .values()
            .filter(|e| !e.is_dir && e.hidden_enumerations > 0)
            .count();
        DatedCardSnapshot {
            card_id: self.config.card_id.clone(),
            storage_id: self.config.storage_id,
            visible_objects,
            pending_objects,
            captures_completed: self.captures_completed,
            next_number: self.next_number,
            last_capture_date: self
                .last_timestamp
                .and_then(|ts| format_ptp_datetime(ts).ok()),
            config: self.config.clone(),
        }
    }

    fn insert_pair(
        &mut self,
        by_handle: &mut BTreeMap<ObjectHandle, Entry>,
        capture_date: &str,
        exif_datetime: &str,
        hidden_enumerations: u32,
    ) -> Result<Vec<ObjectHandle>, String> {
        let shot_number = check_file_number(self.next_number)?;
        let jpg_handle = self.next_handle;
        let raf_handle = jpg_handle
            .checked_add(1)
            .ok_or_else(|| "dated card object handle overflow".to_string())?;
        let next_handle = raf_handle
            .checked_add(1)
            .ok_or_else(|| "dated card object handle overflow".to_string())?;
        let jpg = self.build_object_entry(
            jpg_handle,
            shot_number,
            "JPG",
            format::EXIF_JPEG,
            capture_date,
            hidden_enumerations,
            build_dated_jpeg(
                &self.config.card_id,
                &format!("DSCF{shot_number:04}.JPG"),
                capture_date,
                exif_datetime,
                shot_number,
            ),
        );
        let raf = self.build_object_entry(
            raf_handle,
            shot_number,
            "RAF",
            fmt::RAF,
            capture_date,
            hidden_enumerations,
            build_dated_raf(
                &self.config.card_id,
                &format!("DSCF{shot_number:04}.RAF"),
                capture_date,
                exif_datetime,
                shot_number,
            ),
        );
        self.next_number += 1;
        self.next_handle = next_handle;
        by_handle.insert(jpg.handle, jpg);
        by_handle.insert(raf.handle, raf);
        Ok(vec![jpg_handle, raf_handle])
    }

    #[allow(clippy::too_many_arguments)]
    fn build_object_entry(
        &self,
        handle: ObjectHandle,
        shot_number: u32,
        extension: &str,
        object_format: u16,
        capture_date: &str,
        hidden_enumerations: u32,
        bytes: Vec<u8>,
    ) -> Entry {
        let filename = format!("DSCF{shot_number:04}.{extension}");
        let size = bytes.len() as u64;
        Entry {
            handle,
            path: PathBuf::from(format!("DCIM/100_FUJI/{filename}")),
            parent: self.folder_handle,
            is_dir: false,
            size,
            format: object_format,
            storage_id: self.config.storage_id,
            capture_date: capture_date.to_string(),
            hidden_enumerations,
            backing: EntryBacking::Memory(Arc::new(bytes)),
            preview: OnceLock::new(),
        }
    }
}

fn check_file_number(number: u32) -> Result<u32, String> {
    if number == 0 || number > MAX_FILE_NUMBER {
        return Err(format!(
            "dated card file numbering exceeded DCF limit {MAX_FILE_NUMBER}"
        ));
    }
    Ok(number)
}

/// Parse a PTP basic ISO 8601 datetime (`YYYYMMDDTHHMMSS`) into Unix seconds.
pub fn parse_ptp_datetime(value: &str) -> Result<u64, String> {
    let bytes = value.as_bytes();
    if bytes.len() != 15 || bytes[8] != b'T' {
        return Err(format!(
            "invalid PTP capture date '{value}'; expected YYYYMMDDTHHMMSS"
        ));
    }
    let parse_digits = |slice: &[u8]| -> Result<u32, String> {
        if !slice.iter().all(u8::is_ascii_digit) {
            return Err(format!(
                "invalid PTP capture date '{value}'; expected YYYYMMDDTHHMMSS"
            ));
        }
        std::str::from_utf8(slice)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("invalid PTP capture date '{value}'"))
    };
    let year = i64::from(parse_digits(&bytes[0..4])?);
    let month = parse_digits(&bytes[4..6])?;
    let day = parse_digits(&bytes[6..8])?;
    let hour = parse_digits(&bytes[9..11])?;
    let minute = parse_digits(&bytes[11..13])?;
    let second = parse_digits(&bytes[13..15])?;

    if !(1970..=MAX_PTP_YEAR).contains(&year) {
        return Err(format!(
            "PTP capture date year {year} must be in 1970..={MAX_PTP_YEAR}"
        ));
    }
    if !(1..=12).contains(&month) {
        return Err(format!("PTP capture date month {month} out of range"));
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(format!(
            "PTP capture date day {day} out of range for {year:04}-{month:02}"
        ));
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!(
            "PTP capture date time {hour:02}:{minute:02}:{second:02} out of range"
        ));
    }
    let days = days_from_civil(year, month, day);
    debug_assert!(days >= 0);
    Ok(days as u64 * SECONDS_PER_DAY
        + u64::from(hour) * 3600
        + u64::from(minute) * 60
        + u64::from(second))
}

/// Format Unix seconds as a PTP basic ISO 8601 datetime (`YYYYMMDDTHHMMSS`).
pub fn format_ptp_datetime(unix_secs: u64) -> Result<String, String> {
    let (year, month, day, hour, minute, second) = split_unix_secs(unix_secs)?;
    Ok(format!(
        "{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}"
    ))
}

fn format_exif_datetime(unix_secs: u64) -> Result<String, String> {
    let (year, month, day, hour, minute, second) = split_unix_secs(unix_secs)?;
    Ok(format!(
        "{year:04}:{month:02}:{day:02} {hour:02}:{minute:02}:{second:02}\0"
    ))
}

fn split_unix_secs(unix_secs: u64) -> Result<(i64, u32, u32, u32, u32, u32), String> {
    let days = i64::try_from(unix_secs / SECONDS_PER_DAY)
        .map_err(|_| "PTP capture date timestamp overflow".to_string())?;
    let rem = (unix_secs % SECONDS_PER_DAY) as u32;
    let (year, month, day) = civil_from_days(days);
    if !(1970..=MAX_PTP_YEAR).contains(&year) {
        return Err(format!(
            "PTP capture date year {year} exceeds supported range 1970..={MAX_PTP_YEAR}"
        ));
    }
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    Ok((year, month, day, hour, minute, second))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

// Howard Hinnant's civil-calendar conversion (proleptic Gregorian, UTC).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn build_thumbnail_jpeg(card_id: &str, filename: &str, capture_date: &str) -> Vec<u8> {
    let comment = format!("{card_id}|{filename}|{capture_date}|thumb");
    let comment_bytes = comment.as_bytes();
    let comment_len = (comment_bytes.len() + 2) as u16;
    let mut out = Vec::with_capacity(BASE_JPEG.len() + comment_bytes.len() + 4);
    out.extend_from_slice(&BASE_JPEG[..2]); // SOI
    out.extend_from_slice(&[0xff, 0xfe]); // COM
    out.extend_from_slice(&comment_len.to_be_bytes());
    out.extend_from_slice(comment_bytes);
    out.extend_from_slice(&BASE_JPEG[2..]);
    out
}

fn build_dated_jpeg(
    card_id: &str,
    filename: &str,
    capture_date: &str,
    exif_datetime: &str,
    shot_number: u32,
) -> Vec<u8> {
    let thumb = build_thumbnail_jpeg(card_id, filename, capture_date);
    let datetime_bytes = exif_datetime.as_bytes();
    debug_assert_eq!(datetime_bytes.len(), 20);

    // Little-endian TIFF layout inside EXIF APP1:
    //   0..8:   TIFF header ("II", 42, ifd0=8)
    //   8..38:  IFD0 (2 entries: DateTime 0x0132, ExifIFDPointer 0x8769; next=ifd1)
    //   38..56: Exif SubIFD (1 entry: DateTimeOriginal 0x9003; next=0)
    //   56..86: IFD1 (2 entries: JPEGInterchangeFormat 0x0201, Length 0x0202; next=0)
    //   86..106: ASCII datetime string ("YYYY:MM:DD HH:MM:SS\0")
    //   106..:  Embedded JPEG thumbnail
    const IFD0_OFFSET: u32 = 8;
    const EXIF_IFD_OFFSET: u32 = 38;
    const IFD1_OFFSET: u32 = 56;
    const DATETIME_OFFSET: u32 = 86;
    const THUMB_OFFSET: u32 = 106;

    let mut tiff = Vec::with_capacity(THUMB_OFFSET as usize + thumb.len());
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&IFD0_OFFSET.to_le_bytes());

    // IFD0
    tiff.extend_from_slice(&2u16.to_le_bytes());
    // 0x0132 DateTime (ASCII, count 20)
    tiff.extend_from_slice(&0x0132u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&20u32.to_le_bytes());
    tiff.extend_from_slice(&DATETIME_OFFSET.to_le_bytes());
    // 0x8769 ExifIFDPointer (LONG, count 1)
    tiff.extend_from_slice(&0x8769u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&EXIF_IFD_OFFSET.to_le_bytes());
    tiff.extend_from_slice(&IFD1_OFFSET.to_le_bytes());
    debug_assert_eq!(tiff.len(), EXIF_IFD_OFFSET as usize);

    // Exif SubIFD
    tiff.extend_from_slice(&1u16.to_le_bytes());
    // 0x9003 DateTimeOriginal (ASCII, count 20)
    tiff.extend_from_slice(&0x9003u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&20u32.to_le_bytes());
    tiff.extend_from_slice(&DATETIME_OFFSET.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(tiff.len(), IFD1_OFFSET as usize);

    // IFD1
    tiff.extend_from_slice(&2u16.to_le_bytes());
    // 0x0201 JPEGInterchangeFormat (LONG, count 1)
    tiff.extend_from_slice(&0x0201u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&THUMB_OFFSET.to_le_bytes());
    // 0x0202 JPEGInterchangeFormatLength (LONG, count 1)
    tiff.extend_from_slice(&0x0202u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&(thumb.len() as u32).to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(tiff.len(), DATETIME_OFFSET as usize);

    tiff.extend_from_slice(datetime_bytes);
    debug_assert_eq!(tiff.len(), THUMB_OFFSET as usize);
    tiff.extend_from_slice(&thumb);

    let mut app1_data = Vec::with_capacity(6 + tiff.len());
    app1_data.extend_from_slice(b"Exif\0\0");
    app1_data.extend_from_slice(&tiff);
    let app1_len = (app1_data.len() + 2) as u16;

    // Deterministic per-shot comment gives each capture distinct bytes and size.
    let pad_len = (shot_number as usize) % 37;
    let mut comment = format!("{card_id}|{filename}|{capture_date}|full|").into_bytes();
    for i in 0..pad_len {
        comment.push(b'a' + ((shot_number as usize + i) % 26) as u8);
    }
    let comment_len = (comment.len() + 2) as u16;

    let mut jpeg = Vec::with_capacity(BASE_JPEG.len() + app1_data.len() + comment.len() + 8);
    jpeg.extend_from_slice(&BASE_JPEG[..2]); // SOI
    jpeg.extend_from_slice(&[0xff, 0xe1]); // APP1 EXIF
    jpeg.extend_from_slice(&app1_len.to_be_bytes());
    jpeg.extend_from_slice(&app1_data);
    jpeg.extend_from_slice(&[0xff, 0xfe]); // COM
    jpeg.extend_from_slice(&comment_len.to_be_bytes());
    jpeg.extend_from_slice(&comment);
    jpeg.extend_from_slice(&BASE_JPEG[2..]);
    jpeg
}

fn build_dated_raf(
    card_id: &str,
    filename: &str,
    capture_date: &str,
    exif_datetime: &str,
    shot_number: u32,
) -> Vec<u8> {
    let preview = build_dated_jpeg(card_id, filename, capture_date, exif_datetime, shot_number);
    let raw_len = 4096 + (shot_number as usize % 64) * 16;
    let seed = stable_seed(card_id, filename, capture_date);

    let mut raf = vec![0u8; RAF_PREVIEW_OFFSET];
    raf[0..b"FUJIFILMCCD-RAW".len()].copy_from_slice(b"FUJIFILMCCD-RAW");
    raf[0x3c..0x40].copy_from_slice(b"0201");
    raf[0x54..0x58].copy_from_slice(&(RAF_PREVIEW_OFFSET as u32).to_be_bytes());
    raf[0x58..0x5c].copy_from_slice(&(preview.len() as u32).to_be_bytes());
    raf.extend_from_slice(&preview);
    raf.reserve(raw_len);
    for i in 0..raw_len as u64 {
        raf.push((i.wrapping_mul(2654435761).wrapping_add(seed)) as u8);
    }
    raf
}

fn stable_seed(card_id: &str, filename: &str, capture_date: &str) -> u64 {
    // FNV-1a 64-bit hash for deterministic cross-platform payload bytes.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [
        card_id.as_bytes(),
        filename.as_bytes(),
        capture_date.as_bytes(),
    ] {
        for &byte in part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= u64::from(b'|');
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
