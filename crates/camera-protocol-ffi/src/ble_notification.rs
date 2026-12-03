//! Encode the response to an observed notification on a host-owned BLE link.

use camera_config::index::{BleNotificationResponse, BleNotificationWriteEncoding};

use crate::{executor::resolve_plan_ref, CodecError, ConfigStore};

/// The host's local Gregorian civil time sampled for a single request.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct BleLocalDateTime {
    pub year: u16,
    /// January is 1.
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl BleLocalDateTime {
    fn encode(self) -> Result<Vec<u8>, CodecError> {
        let Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        } = self;
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => 28 + u8::from(leap),
            _ => 0,
        };
        if year == 0 || day == 0 || day > days || hour > 23 || minute > 59 || second > 59 {
            return Err(CodecError::Encode("invalid local civil date/time".into()));
        }
        let [year_low, year_high] = year.to_le_bytes();
        Ok(vec![year_low, year_high, month, day, hour, minute, second])
    }
}

/// One acknowledged GATT write on the link that delivered the notification.
#[derive(Debug, Clone, uniffi::Record)]
pub struct BleNotificationWrite {
    pub characteristic: String,
    pub value: Vec<u8>,
}

#[uniffi::export]
impl ConfigStore {
    /// Notification sources to service from subscription until disconnect.
    /// An unresolvable BLE plan handle returns an error.
    pub fn ble_notification_response_sources(
        &self,
        plan_handle: String,
    ) -> Result<Vec<String>, CodecError> {
        Ok(rules(self, &plan_handle)?
            .iter()
            .map(|rule| rule.notify_gatt.clone())
            .collect())
    }

    /// Evaluate each notification independently. A result carries no evidence
    /// about pairing completion. The caller owns the subscribed link's lifetime.
    pub fn ble_notification_response(
        &self,
        plan_handle: String,
        characteristic: String,
        notification: Vec<u8>,
        local_time: BleLocalDateTime,
    ) -> Result<Option<BleNotificationWrite>, CodecError> {
        let Some(rule) = rules(self, &plan_handle)?.iter().find(|rule| {
            rule.notify_gatt.eq_ignore_ascii_case(&characteristic)
                && camera_config::parse_hex_bytes(&rule.match_payload).as_deref()
                    == Some(notification.as_slice())
        }) else {
            return Ok(None);
        };
        let value = match rule.write_encoding {
            BleNotificationWriteEncoding::LocalDateTime => local_time.encode()?,
        };
        Ok(Some(BleNotificationWrite {
            characteristic: rule.write_gatt.clone(),
            value,
        }))
    }
}

fn rules<'a>(
    store: &'a ConfigStore,
    plan_handle: &str,
) -> Result<&'a [BleNotificationResponse], CodecError> {
    let resolved = resolve_plan_ref(store, plan_handle, CodecError::Encode)?;
    resolved
        .view
        .ble
        .as_ref()
        .and_then(|ble| ble.establishment(&resolved.mechanism))
        .map(|plan| plan.notification_responses.as_slice())
        .ok_or_else(|| CodecError::Encode(format!("unknown BLE establishment plan {plan_handle}")))
}
