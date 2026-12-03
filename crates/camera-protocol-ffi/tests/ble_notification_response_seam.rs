use camera_protocol_ffi::{BleLocalDateTime, CodecError};
use camera_sim::{BleEvent, BleResponder};

mod common;

const DATE_STATE: &str = "F9150137-5D40-4801-A8DC-F7FC5B01DA50";
const LOCAL_TIME: &str = "B9BFD37F-CCAD-4D36-A1EE-018E792B3EDF";
const LOCATION_STATE: &str = "AD06C7B7-F41A-46F4-A29A-712055319122";

const JANUARY: BleLocalDateTime = BleLocalDateTime {
    year: 2026,
    month: 1,
    day: 2,
    hour: 3,
    minute: 4,
    second: 5,
};

const DECEMBER: BleLocalDateTime = BleLocalDateTime {
    year: 2026,
    month: 12,
    day: 31,
    hour: 23,
    minute: 59,
    second: 58,
};

#[test]
fn responds_to_each_xa7_date_request_on_pair_and_reconnect() {
    let store = common::real_fuji_store();
    let fresh = store
        .establishment("xa7".into(), "ble".into(), vec![])
        .unwrap();
    assert_eq!(fresh.mechanism, "legacy-app-pair");
    for handle in [fresh.plan_handle.as_str(), "xa7:legacy-app-reconnect"] {
        assert_eq!(
            store
                .ble_notification_response_sources(handle.into())
                .unwrap(),
            [DATE_STATE]
        );
        let mut camera = BleResponder::new([DATE_STATE.into(), LOCAL_TIME.into()]);
        camera.connect();
        camera.discover_services().unwrap();
        camera
            .subscribe(DATE_STATE, camera_config::index::CccdMode::Notify)
            .unwrap();
        assert!(camera.take_notification(DATE_STATE).is_none());
        assert!(camera.written(LOCAL_TIME).is_empty());

        // The first CCCD sequence and a later camera prompt both issued 01 00
        // in #606. These test clocks are synthetic and differ on each request.
        for (clock, expected) in [
            (JANUARY, [0xea, 0x07, 1, 2, 3, 4, 5]),
            (DECEMBER, [0xea, 0x07, 12, 31, 23, 59, 58]),
        ] {
            camera = camera.queue_notification(DATE_STATE, &[1, 0]);
            let notification = camera.take_notification(DATE_STATE).unwrap();
            let write = store
                .ble_notification_response(handle.into(), DATE_STATE.into(), notification, clock)
                .unwrap()
                .expect("exact request produces a write");
            assert_eq!(write.characteristic, LOCAL_TIME);
            assert_eq!(write.value, expected);
            camera.write(&write.characteristic, &write.value).unwrap();
        }
        assert_eq!(camera.written(LOCAL_TIME).len(), 2);
        assert!(camera
            .log()
            .iter()
            .all(|event| !matches!(event, BleEvent::Read { .. })));
    }
}

#[test]
fn other_notifications_and_plans_produce_no_date_write() {
    let store = common::real_fuji_store();
    for (characteristic, payload) in [
        (LOCATION_STATE, vec![1, 0]),
        (DATE_STATE, vec![]),
        (DATE_STATE, vec![1]),
        (DATE_STATE, vec![1, 0, 0]),
        (DATE_STATE, vec![0, 0]),
        (DATE_STATE, vec![1, 1]),
    ] {
        assert!(store
            .ble_notification_response("xa7:ble".into(), characteristic.into(), payload, JANUARY)
            .unwrap()
            .is_none());
    }
    for handle in ["gfx100ii:ble", "xa7:legacy-app-establish-wifi-ap"] {
        assert!(store
            .ble_notification_response_sources(handle.into())
            .unwrap()
            .is_empty());
        assert!(store
            .ble_notification_response(handle.into(), DATE_STATE.into(), vec![1, 0], JANUARY)
            .unwrap()
            .is_none());
    }
}

#[test]
fn date_encoding_rejects_an_invalid_local_clock() {
    let store = common::real_fuji_store();
    for clock in [
        BleLocalDateTime {
            month: 0,
            ..JANUARY
        },
        BleLocalDateTime {
            month: 2,
            day: 29,
            ..JANUARY
        },
        BleLocalDateTime {
            hour: 24,
            ..JANUARY
        },
    ] {
        assert!(matches!(
            store.ble_notification_response("xa7:ble".into(), DATE_STATE.into(), vec![1, 0], clock),
            Err(CodecError::Encode(_))
        ));
    }
    let leap_day = BleLocalDateTime {
        year: 2024,
        month: 2,
        day: 29,
        ..JANUARY
    };
    let write = store
        .ble_notification_response(
            "xa7:ble".into(),
            DATE_STATE.to_ascii_lowercase(),
            vec![1, 0],
            leap_day,
        )
        .unwrap()
        .unwrap();
    assert_eq!(write.value, [0xe8, 0x07, 2, 29, 3, 4, 5]);
}

#[test]
fn notification_response_rules_reject_unusable_declarations() {
    let index = common::data("fuji/index.yaml");
    for (current, replacement, expected_error) in [
        (
            "matchPayload: \"0100\"",
            "matchPayload: \"01x\"",
            "nonempty hex byte string",
        ),
        (
            "writeGatt: localDateTime",
            "writeGatt: absentGatt",
            "undefined gatt symbolic name",
        ),
        (
            "notifyGatt: dateSyncState",
            "notifyGatt: apState",
            "top-level notify subscription",
        ),
    ] {
        let invalid = index.replace(current, replacement);
        assert_ne!(index, invalid, "fixture found in the shipped index");
        let result = camera_config::index::ResolvedManufacturerIndex::from_yaml(&invalid);
        let error = result.expect_err("invalid response rule fails at index load");
        assert!(error.to_string().contains(expected_error), "{error}");
        if replacement == "writeGatt: absentGatt" {
            assert!(
                matches!(error, camera_config::ConfigError::Validation { path, .. }
                if path == "models.xa7.establishments.legacy-app-pair.notificationResponses[0].writeGatt")
            );
        }
    }
}

#[test]
fn invalid_ble_plan_handles_produce_an_error() {
    let store = common::real_fuji_store();
    for handle in [
        "bad",
        "xa7:unknown-plan",
        "unknown-model:ble",
        "gfx100ii:usb",
    ] {
        assert!(matches!(
            store.ble_notification_response_sources(handle.into()),
            Err(CodecError::Encode(_))
        ));
        assert!(matches!(
            store.ble_notification_response(handle.into(), DATE_STATE.into(), vec![1, 0], JANUARY),
            Err(CodecError::Encode(_))
        ));
    }
}

#[test]
fn index_rejects_duplicate_notification_response_sources() {
    let index = common::data("fuji/index.yaml");
    let rule = "            - { notifyGatt: dateSyncState, matchPayload: \"0100\", writeGatt: localDateTime, writeEncoding: localDateTime }";
    let invalid = index.replacen(rule, &format!("{rule}\n{rule}"), 1);
    assert_ne!(index, invalid, "date rule found in the shipped index");
    let error = camera_config::index::ResolvedManufacturerIndex::from_yaml(&invalid)
        .expect_err("the source can only appear once in a plan's rules");
    assert!(
        error
            .to_string()
            .contains("duplicate notification response source"),
        "{error}"
    );
}

#[test]
fn index_rejects_notification_response_rules_on_usb_plans() {
    let index = common::data("fuji/index.yaml");
    let anchor = "          mechanism: usb-claim-open";
    let invalid = index.replacen(anchor, &format!("{anchor}\n          notificationResponses:\n            - {{ notifyGatt: dateSyncState, matchPayload: \"0100\", writeGatt: localDateTime, writeEncoding: localDateTime }}"), 1);
    assert_ne!(index, invalid, "USB plan found in the shipped index");
    let error = camera_config::index::ResolvedManufacturerIndex::from_yaml(&invalid)
        .expect_err("USB plans have no BLE link");
    assert!(
        error
            .to_string()
            .contains("notificationResponses requires a BLE link"),
        "{error}"
    );
}
