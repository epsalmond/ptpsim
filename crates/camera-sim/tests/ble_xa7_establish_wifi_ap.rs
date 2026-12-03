use std::collections::BTreeMap;
use std::path::PathBuf;

use camera_config::index::{
    FamilyBleBlock, ModelView, ResolvedManufacturerIndex, RetryFailureKind,
};
use camera_config::CameraManifest;
use camera_media_store::MediaStore;
use camera_sim::{
    walk_establishment, walk_ptpip_in, BleError, BleEvent, BleResponder, Engine, Reply, WalkError,
};
use ptp_core::codes::{op, resp};
use ptp_core::{DeviceInfo, OperationRequest, PropValue};

const PAIRING_KEY_HEX: &str = "095ee904";
const PAIRING_KEY_BYTES: &[u8] = &[0x09, 0x5e, 0xe9, 0x04];
const MODEL_NUMBER: &str = "00002A24-0000-1000-8000-00805F9B34FB";
const MANUFACTURER_NAME: &str = "00002A29-0000-1000-8000-00805F9B34FB";
fn data(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn xa7() -> ModelView {
    ResolvedManufacturerIndex::from_yaml(&data("fuji/index.yaml"))
        .expect("Fuji index loads")
        .models
        .into_iter()
        .find(|model| model.id == "xa7")
        .expect("X-A7 model")
}

/// Returns the engine with the guard for its media root. `tempfile` creates the
/// root exclusively under a random name and removes it when the guard drops.
fn engine() -> (Engine, tempfile::TempDir) {
    let manifest =
        CameraManifest::from_yaml(&data("fuji/xa7/xa7.yaml")).expect("X-A7 manifest loads");
    let root = tempfile::Builder::new()
        .prefix("ptpsim-xa7-device-info-")
        .tempdir()
        .expect("create X-A7 media root");
    let mut store = MediaStore::open(root.path()).expect("open X-A7 media store");
    store.scan().expect("scan X-A7 media store");
    (Engine::new(manifest, store), root)
}

fn request(code: u16, transaction_id: u32, params: Vec<u32>) -> OperationRequest {
    OperationRequest {
        data_phase_info: 1,
        code,
        transaction_id,
        params,
    }
}

fn data_reply(reply: Reply) -> Vec<u8> {
    match reply {
        Reply::Data { data, response } => {
            assert_eq!(response.code, 0x2001, "OK expected");
            data
        }
        other => panic!("expected data reply, got {other:?}"),
    }
}

fn uuid(ble: &FamilyBleBlock, name: &str) -> String {
    ble.gatt
        .get(name)
        .unwrap_or_else(|| panic!("missing GATT key {name}"))
        .clone()
}

fn responder(ble: &FamilyBleBlock, ap_states: Vec<Vec<u8>>) -> BleResponder {
    let pairing_key = uuid(ble, "pairingKey");
    let launch = uuid(ble, "functionLaunchRequest");
    let ap_state = uuid(ble, "apState");
    let ssid = uuid(ble, "cameraSSIDNameString");
    BleResponder::new(vec![
        pairing_key.clone(),
        launch,
        ap_state.clone(),
        ssid.clone(),
    ])
    .with_pairing_key_gate(&pairing_key, PAIRING_KEY_BYTES)
    .serve_read_sequence(&ap_state, ap_states)
    .serve_read(&ssid, b"FUJIFILM-X-A7-1361\0")
}

fn walk(
    steps: &[camera_config::index::Step],
    responder: &mut BleResponder,
) -> Result<camera_sim::WalkOutcome, WalkError> {
    let scope = BTreeMap::from([("pairingKeyBytes".to_string(), PAIRING_KEY_HEX.to_string())]);
    let params = BTreeMap::from([("launchMode".to_string(), "1".to_string())]);
    walk_establishment(responder, steps, &scope, &BTreeMap::new(), &params)
}

#[test]
fn device_info_advertises_property_operations_used_by_the_manifest() {
    let (mut engine, _media_root) = engine();
    engine.bind_connection("legacy-app");
    let open = engine.on_operation(&request(0x1002, 1, vec![1]), None);
    assert!(matches!(open, Reply::Response(response) if response.code == 0x2001));
    let device_info = DeviceInfo::decode(&data_reply(
        engine.on_operation(&request(0x1001, 2, vec![]), None),
    ))
    .expect("decode X-A7 DeviceInfo");
    for operation in [0x1001, 0x1014, 0x1015, 0x1016] {
        assert!(
            device_info.operations_supported.contains(&operation),
            "DeviceInfo omits 0x{operation:04x}"
        );
    }
}

#[test]
fn xa7_legacy_app_d212_and_property_dispositions_match_hardware_evidence() {
    use protocol_primitives::quirk::{
        parse_typed_record_stream, RecordStreamDescriptor, RecordStreamLayout, RecordValueEncoding,
    };

    let (mut engine, _media_root) = engine();
    engine.bind_connection("legacy-app");
    let open = engine.on_operation(&request(op::OPEN_SESSION, 1, vec![1]), None);
    assert!(matches!(open, Reply::Response(response) if response.code == resp::OK));

    let device_info = DeviceInfo::decode(&data_reply(
        engine.on_operation(&request(op::GET_DEVICE_INFO, 2, vec![]), None),
    ))
    .expect("decode X-A7 DeviceInfo");
    assert!(device_info
        .operations_supported
        .contains(&op::GET_DEVICE_INFO));
    assert!(device_info.device_properties_supported.contains(&0xdf00));
    assert!(device_info.device_properties_supported.contains(&0xd212));

    let descriptor = RecordStreamDescriptor::new(
        RecordStreamLayout::D212,
        [
            (0xdf00, RecordValueEncoding::Fixed { width: 4 }),
            (0xd220, RecordValueEncoding::Fixed { width: 4 }),
            (0xd222, RecordValueEncoding::Fixed { width: 4 }),
            (0xd52f, RecordValueEncoding::Fixed { width: 4 }),
            (0xd400, RecordValueEncoding::Fixed { width: 4 }),
            (0xd401, RecordValueEncoding::Fixed { width: 4 }),
        ],
    )
    .expect("valid D212 descriptor");

    let d212_initial =
        data_reply(engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 3, vec![0xd212]), None));
    assert_eq!(d212_initial.len(), 38);
    let parsed_initial = parse_typed_record_stream(&d212_initial, &descriptor).expect("decode");
    assert!(parsed_initial.diagnostics.is_empty());
    assert_eq!(
        parsed_initial.records,
        vec![
            (0xdf00, PropValue::U32(4)),
            (0xd220, PropValue::U32(0)),
            (0xd222, PropValue::U32(0)),
            (0xd52f, PropValue::U32(0)),
            (0xd400, PropValue::U32(0)),
            (0xd401, PropValue::U32(0)),
        ]
    );

    // Direct GetDevicePropValue(0xdf00) returns 0x2007 (InvalidCodeFormat).
    let df00_direct =
        engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 4, vec![0xdf00]), None);
    assert!(
        matches!(df00_direct, Reply::Response(ref r) if r.code == resp::INVALID_CODE_FORMAT),
        "expected 0x2007 on direct 0xdf00 read, got {df00_direct:?}"
    );

    // GetDevicePropDesc returns 0x200a for 0xdf00, 0xdf01, 0xdf22, and 0xdf24.
    for (offset, code) in [0xdf00u32, 0xdf01, 0xdf22, 0xdf24].into_iter().enumerate() {
        let reply = engine.on_operation(
            &request(op::GET_DEVICE_PROP_DESC, 10 + offset as u32, vec![code]),
            None,
        );
        assert!(
            matches!(reply, Reply::Response(ref r) if r.code == resp::DEVICE_PROP_NOT_SUPPORTED),
            "expected 0x200a for GetDevicePropDesc(0x{code:04x}), got {reply:?}"
        );
    }

    // Direct GetDevicePropValue succeeds for 0xdf01 (u16), 0xdf22 (u32), and 0xdf24 (u32).
    let df01_payload = data_reply(
        engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 20, vec![0xdf01]), None),
    );
    assert_eq!(df01_payload.len(), 2, "0xdf01");

    let df22_payload = data_reply(
        engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 21, vec![0xdf22]), None),
    );
    assert_eq!(df22_payload, 5u32.to_le_bytes(), "0xdf22");

    let df24_payload = data_reply(
        engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 22, vec![0xdf24]), None),
    );
    assert_eq!(df24_payload, 0x0002_0009u32.to_le_bytes(), "0xdf24");

    // SetDevicePropValue(0xdf00) still succeeds and updates subsequent 0xd212 reads.
    let set_df00 = engine.on_operation(
        &OperationRequest {
            data_phase_info: 2,
            code: op::SET_DEVICE_PROP_VALUE,
            transaction_id: 30,
            params: vec![0xdf00],
        },
        Some(&6u16.to_le_bytes()),
    );
    assert!(matches!(set_df00, Reply::Response(r) if r.code == resp::OK));
    let d212_after = data_reply(
        engine.on_operation(&request(op::GET_DEVICE_PROP_VALUE, 31, vec![0xd212]), None),
    );
    let parsed_after = parse_typed_record_stream(&d212_after, &descriptor).expect("decode");
    assert_eq!(parsed_after.records[0], (0xdf00, PropValue::U32(6)));
}

#[test]
fn xa7_legacy_app_mode_entries_walk_cleanly_via_d212() {
    let manifest =
        CameraManifest::from_yaml(&data("fuji/xa7/xa7.yaml")).expect("X-A7 manifest loads");
    let cases = [
        ("photo-receiver", 4u16, 8u16),
        ("photo-receiver", 6u16, 8u16),
        ("photo-receiver", 2u16, 1u16),
        ("photo-viewer", 4u16, 9u16),
        ("photo-viewer", 6u16, 9u16),
        ("photo-viewer", 2u16, 2u16),
        ("gps-assist", 4u16, 10u16),
        ("gps-assist", 6u16, 10u16),
        ("gps-assist", 2u16, 17u16),
    ];

    for (mode, df00_value, expected_df01) in cases {
        let (mut engine, _media_root) = engine();
        engine.bind_connection("legacy-app");
        let open = engine.on_operation(&request(op::OPEN_SESSION, 1, vec![1]), None);
        assert!(matches!(open, Reply::Response(response) if response.code == resp::OK));
        if df00_value != 4 {
            let set = engine.on_operation(
                &OperationRequest {
                    data_phase_info: 2,
                    code: op::SET_DEVICE_PROP_VALUE,
                    transaction_id: 2,
                    params: vec![0xdf00],
                },
                Some(&df00_value.to_le_bytes()),
            );
            assert!(matches!(set, Reply::Response(response) if response.code == resp::OK));
        }

        let entry = manifest.connections["legacy-app"]
            .entries
            .iter()
            .find(|entry| entry.to == mode)
            .unwrap_or_else(|| panic!("missing {mode} entry"));
        let steps = entry.ptp_steps().expect("PTP steps");
        let outcome = walk_ptpip_in(&mut engine, steps, &BTreeMap::new(), Some("legacy-app"))
            .unwrap_or_else(|error| panic!("{mode} with 0xdf00={df00_value} failed: {error}"));
        assert_eq!(outcome.observed.get(0xdf00), Some(i64::from(df00_value)));
        assert_eq!(
            engine.state().props.get(&0xdf01),
            Some(&PropValue::U16(expected_df01)),
            "{mode} with 0xdf00={df00_value}"
        );
        assert_eq!(
            engine.state().active_mode.as_deref(),
            Some(mode),
            "{mode} with 0xdf00={df00_value}"
        );
    }
}

#[test]
fn ap_start_polls_reads_until_state_one_and_binds_ssid() {
    let view = xa7();
    let ble = view.ble.as_ref().expect("X-A7 BLE block");
    let steps = &ble
        .establishment("legacy-app-establish-wifi-ap")
        .expect("legacy app AP plan")
        .steps;
    let mut responder = responder(ble, vec![vec![0, 0], vec![1, 0]]);
    let outcome = walk(steps, &mut responder).expect("AP read polling succeeds");
    assert_eq!(outcome.scope.get("apState").map(String::as_str), Some("1"));
    assert_eq!(
        outcome.scope.get("ssid").map(String::as_str),
        Some("FUJIFILM-X-A7-1361")
    );
    let ap_state = uuid(ble, "apState");
    assert_eq!(
        responder
            .log()
            .iter()
            .filter(|event| matches!(event, BleEvent::Read { uuid } if uuid == &ap_state))
            .count(),
        2
    );
}

#[test]
fn ap_state_zero_remains_pending_instead_of_rejecting() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let steps = &ble
        .establishment("legacy-app-establish-wifi-ap")
        .unwrap()
        .steps;
    let mut responder = responder(ble, vec![vec![0, 0]]);
    let Err(error) = walk(steps, &mut responder) else {
        panic!("sticky zero must reach the deadline");
    };
    assert_eq!(error.kind, RetryFailureKind::DeadlineExceeded);
}

#[test]
fn ap_state_two_keeps_the_poll_waiting() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let steps = &ble
        .establishment("legacy-app-establish-wifi-ap")
        .unwrap()
        .steps;
    let mut responder = responder(ble, vec![vec![2, 0], vec![2, 0], vec![1, 0]]);
    let outcome = walk(steps, &mut responder).expect("launching then launched succeeds");
    assert_eq!(outcome.scope.get("apState").map(String::as_str), Some("1"));
}

/// State 3 means reserved or automatic transfer in the legacy vendor mobile
/// app, which ends the launch as not connectable. The walk surfaces it as
/// `ConditionRejected`; consumers present it as the camera being in its
/// reserved (automatic) transfer state, not as a refusal.
#[test]
fn ap_state_three_ends_the_launch_as_not_connectable() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let steps = &ble
        .establishment("legacy-app-establish-wifi-ap")
        .unwrap()
        .steps;
    let mut responder = responder(ble, vec![vec![3, 0]]);
    let Err(error) = walk(steps, &mut responder) else {
        panic!("state three must end the launch");
    };
    assert_eq!(error.kind, RetryFailureKind::ConditionRejected);
    assert_eq!(error.step, "steps[5].bleAwaitUntil");
    assert_eq!(
        error.context,
        [(
            "rejectionReason".to_string(),
            "reserved_image_transfer".to_string()
        )]
        .into()
    );
}

/// Characteristics the X-A7 registration plan touches, by GATT key, with the
/// bytes this simulated camera serves on read. `None` marks a characteristic
/// that is written or subscribed but never read.
const REGISTRATION_CHARACTERISTICS: &[(&str, Option<&[u8]>)] = &[
    ("pairingKey", None),
    ("deviceNameString", None),
    ("connectedDeviceBleProtocolVersion", None),
    ("protectedSerialString", Some(b"9AB12345\0")),
    ("cameraSSIDNameString", Some(b"FUJIFILM-X-A7-1361\0")),
    ("reservationAfterShooting", Some(&[0x00])),
    ("pairedSmartDeviceCount", Some(&[0x01])),
    ("firmwareRevisionString", Some(b"2.30\0")),
    ("lensProductName", Some(b"XC15-45mm\0")),
    ("lensFirmwareVersion", Some(b"1.00\0")),
    ("wakeupMode", Some(&[0x00])),
    ("startupValue", Some(&[0x00, 0x00, 0x00, 0x00])),
    ("disconnectedReason", Some(&[0x00, 0x00])),
    ("cardState", Some(&[0x01])),
    ("movieButton", Some(&[0x00])),
    ("cameraBleProtocolVersion", Some(&[0x02, 0x00])),
    ("apState", Some(&[0x00, 0x00])),
    ("transferState", Some(&[0x00, 0x00])),
    ("dateSyncState", None),
    ("locationSyncState", None),
    ("firmwareUpdateState", None),
];

/// A simulated X-A7 serving the whole registration surface except `omit`.
/// An omitted key is left out of the catalog, as on a body that does not
/// expose it, so reads, writes and subscribes to it all fail.
fn registration_responder(ble: &FamilyBleBlock, omit: &[&str]) -> BleResponder {
    registration_responder_with(ble, omit, &[], &[])
}

/// As [`registration_responder`]. An `unserved` key stays in the catalog, so
/// writes and subscribes to it succeed, but its reads fail. `extra` adds
/// writable characteristics given by UUID.
fn registration_responder_with(
    ble: &FamilyBleBlock,
    omit: &[&str],
    unserved: &[&str],
    extra: &[&str],
) -> BleResponder {
    let mut catalog: Vec<String> = extra.iter().map(|uuid| uuid.to_string()).collect();
    let mut served = Vec::new();
    for (key, bytes) in REGISTRATION_CHARACTERISTICS {
        if omit.contains(key) {
            continue;
        }
        catalog.push(uuid(ble, key));
        if unserved.contains(key) {
            continue;
        }
        if let Some(bytes) = bytes {
            served.push((uuid(ble, key), *bytes));
        }
    }
    let mut responder = BleResponder::new(catalog)
        .with_peripheral_name("1361X-A7-1361")
        .with_pairing_key_gate(&uuid(ble, "pairingKey"), PAIRING_KEY_BYTES)
        .with_ungated_characteristic(&uuid(ble, "protectedSerialString"));
    for (uuid, bytes) in served {
        responder = responder.serve_read(&uuid, bytes);
    }
    responder
}

fn walk_registration(
    steps: &[camera_config::index::Step],
    responder: &mut BleResponder,
) -> Result<camera_sim::WalkOutcome, WalkError> {
    let scope = BTreeMap::from([("pairingKeyBytes".to_string(), PAIRING_KEY_HEX.to_string())]);
    let params = BTreeMap::from([("terminalName".to_string(), "host".to_string())]);
    walk_establishment(responder, steps, &scope, &BTreeMap::new(), &params)
}

fn registration_steps(ble: &FamilyBleBlock) -> Vec<camera_config::index::Step> {
    ble.establishment("legacy-app-pair")
        .expect("legacy app registration plan")
        .steps
        .clone()
}

#[test]
fn registration_tolerates_missing_optional_reads_like_the_legacy_app() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let mut responder = registration_responder(
        ble,
        &[
            "reservationAfterShooting",
            "pairedSmartDeviceCount",
            "firmwareRevisionString",
        ],
    );
    let outcome = walk_registration(&registration_steps(ble), &mut responder)
        .expect("registration completes past the tolerated reads");
    assert_eq!(
        outcome.summary.tolerated_step_paths,
        [
            "steps[11].bleRead",
            "steps[12].bleRead",
            "steps[13].bleRead"
        ]
    );
    for missing in [
        "reservationAfterShooting",
        "pairedSmartDeviceCount",
        "firmware",
    ] {
        assert!(!outcome.scope.contains_key(missing), "{missing} is unbound");
    }
    assert_eq!(
        outcome.scope.get("cameraSerial").map(String::as_str),
        Some("9AB12345")
    );
    assert_eq!(
        outcome.scope.get("ssid").map(String::as_str),
        Some("FUJIFILM-X-A7-1361")
    );
}

#[test]
fn registration_fails_without_the_serial_or_ssid() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    for (omit, step) in [
        ("protectedSerialString", "steps[9].bleRead"),
        ("cameraSSIDNameString", "steps[10].bleRead"),
    ] {
        let mut responder = registration_responder(ble, &[omit]);
        let Err(error) = walk_registration(&registration_steps(ble), &mut responder) else {
            panic!("a missing {omit} must fail registration");
        };
        assert_eq!(error.step, step, "{omit}");
    }
}

/// The legacy vendor mobile app never marks the link ready when its remaining
/// CCCD writes fail without a callback, as on a dropped link, so a link that
/// drops after the SSID read must fail the walk rather than let every later
/// step fail tolerantly. The responder has no link-drop switch, so the drop is
/// modelled by exposing only the characteristics steps 0 to 10 use: every
/// later read and every later subscribe then fails, as on a dropped link.
#[test]
fn registration_fails_when_the_link_drops_after_the_ssid_read() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let kept = [
        "pairingKey",
        "deviceNameString",
        "connectedDeviceBleProtocolVersion",
        "protectedSerialString",
        "cameraSSIDNameString",
    ];
    let dropped: Vec<&str> = REGISTRATION_CHARACTERISTICS
        .iter()
        .map(|(key, _)| *key)
        .filter(|key| !kept.contains(key))
        .collect();
    let mut responder = registration_responder(ble, &dropped);
    let Err(error) = walk_registration(&registration_steps(ble), &mut responder) else {
        panic!("a dropped link must not complete registration");
    };
    assert_eq!(error.step, "steps[22].bleSubscribe");
}

/// The app marks the link ready without waiting for the tail reads, so after
/// the strict AP-state subscribe the manifest needs one more strict step to
/// catch a drop. A drop just after `steps[22]` is modelled by exposing every
/// characteristic steps 0 to 22 use, with AP state subscribable but no longer
/// readable, and nothing the later steps need. The walk must fail at the tail
/// AP-state read instead of completing.
#[test]
fn registration_fails_when_the_link_drops_after_the_ap_state_subscribe() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let mut responder = registration_responder_with(
        ble,
        &[
            "transferState",
            "dateSyncState",
            "locationSyncState",
            "firmwareUpdateState",
        ],
        &["apState"],
        &[],
    );
    let Err(error) = walk_registration(&registration_steps(ble), &mut responder) else {
        panic!("a dropped link must not complete registration");
    };
    assert_eq!(error.step, "steps[27].bleRead");
}

/// The legacy vendor mobile app sends its second name write when the GAP name
/// read completes, racing the serial read. The manifest produces one of the
/// app's two orders: name, second name write, then serial.
#[test]
fn registration_sends_the_second_name_write_between_the_name_and_serial() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let mut responder = registration_responder(ble, &[]);
    walk_registration(&registration_steps(ble), &mut responder).expect("registration completes");
    let name = uuid(ble, "deviceNameString");
    let serial = uuid(ble, "protectedSerialString");
    let log = responder.log();
    let position = |matches: &dyn Fn(&BleEvent) -> bool, nth: usize| {
        log.iter()
            .enumerate()
            .filter(|(_, event)| matches(event))
            .nth(nth)
            .map(|(index, _)| index)
            .expect("event present")
    };
    let peripheral_name = position(&|event| matches!(event, BleEvent::PeripheralName), 0);
    let second_name_write = position(
        &|event| matches!(event, BleEvent::Write { uuid, .. } if uuid == &name),
        1,
    );
    let serial_read = position(
        &|event| matches!(event, BleEvent::Read { uuid } if uuid == &serial),
        0,
    );
    assert!(peripheral_name < second_name_write);
    assert!(second_name_write < serial_read);
    assert_eq!(
        responder.written(&name),
        [b"host\0".as_slice(), b"host\0".as_slice()],
        "the two name writes are byte-identical"
    );
}

#[test]
fn registration_subscribes_only_to_cccd_characteristics_and_skips_ssid() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let mut responder = registration_responder(ble, &[]);
    walk_registration(&registration_steps(ble), &mut responder).expect("registration completes");
    let subscribed: Vec<&str> = responder
        .log()
        .iter()
        .filter_map(|event| match event {
            BleEvent::Subscribe { uuid, .. } => Some(uuid.as_str()),
            _ => None,
        })
        .collect();
    let expected = [
        uuid(ble, "apState"),
        uuid(ble, "transferState"),
        uuid(ble, "dateSyncState"),
        uuid(ble, "locationSyncState"),
        uuid(ble, "firmwareUpdateState"),
    ];
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(subscribed, expected_refs);
    let ssid = uuid(ble, "cameraSSIDNameString");
    assert!(
        !subscribed.contains(&ssid.as_str()),
        "SSID has no 0x2902 descriptor and must not be subscribed (#622)"
    );
}

/// The simulator models no pairing screen or registration state for the
/// X-A7, because the event that ends the camera's pairing screen is unknown
/// (#355). Client traffic (the name writes, a local-time write, the tail reads,
/// repeated serial reads, a reconnect walk) must not change what the simulated
/// camera serves or make it send anything. The generic responder, with no
/// linked engine, must keep its reads unchanged and send nothing under this
/// client traffic, so no X-A7 test can rely on a write-triggered registration
/// cue that no evidence supports.
#[test]
fn no_client_traffic_changes_simulated_registration_state() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let local_time = uuid(ble, "localDateTime");
    let mut responder = registration_responder_with(ble, &[], &[], &[&local_time]);

    let first = walk_registration(&registration_steps(ble), &mut responder)
        .expect("registration completes");
    assert_eq!(
        first.summary.confirm_outcome,
        camera_sim::EstablishmentConfirmOutcome::NotDeclared
    );
    assert!(first.summary.tolerated_step_paths.is_empty());

    let name = uuid(ble, "deviceNameString");
    let serial = uuid(ble, "protectedSerialString");
    responder
        .write(&local_time, &[0xEA, 0x07, 11, 24, 12, 0, 0])
        .expect("time write accepted");
    responder
        .write(&name, b"host\0")
        .expect("extra name write accepted");
    for _ in 0..3 {
        responder.read(&serial).expect("serial stays readable");
    }

    for (key, bytes) in REGISTRATION_CHARACTERISTICS {
        let uuid = uuid(ble, key);
        if let Some(bytes) = bytes {
            assert_eq!(
                responder.read(&uuid).expect("still served"),
                *bytes,
                "{key} is unchanged by client traffic"
            );
        }
        assert_eq!(
            responder.take_notification(&uuid),
            None,
            "{key} sends nothing in response to client traffic"
        );
    }

    let reconnect = ble
        .establishment("legacy-app-reconnect")
        .expect("legacy app reconnect plan")
        .steps
        .clone();
    let again = walk_registration(&reconnect, &mut responder).expect("reconnect completes");
    assert_eq!(again.scope, first.scope, "the camera answers the same way");
    assert_eq!(
        again.summary.confirm_outcome,
        camera_sim::EstablishmentConfirmOutcome::NotDeclared
    );
    for (key, _) in REGISTRATION_CHARACTERISTICS {
        assert_eq!(
            responder.take_notification(&uuid(ble, key)),
            None,
            "{key} sends nothing after the reconnect walk"
        );
    }
}

fn xa7_gated_responder(ble: &FamilyBleBlock) -> BleResponder {
    registration_responder(ble, &[])
        .serve_read(MANUFACTURER_NAME, b"FUJIFILM")
        .with_ungated_characteristic(MANUFACTURER_NAME)
        .with_locked_att_error(MODEL_NUMBER, 0x80)
}

#[test]
fn xa7_pairing_key_gate_drops_link_on_wrong_key_first_write_and_after_unlock() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let pairing_key = uuid(ble, "pairingKey");
    let ssid = uuid(ble, "cameraSSIDNameString");
    let device_name = uuid(ble, "deviceNameString");
    let proto_version = uuid(ble, "connectedDeviceBleProtocolVersion");
    let mut responder = xa7_gated_responder(ble);

    // Wrong key as first write drops the link.
    responder.connect();
    responder.discover_services().unwrap();
    assert_eq!(
        responder.write(&pairing_key, &[0xff, 0xff, 0xff, 0xff]),
        Err(BleError::PeerDisconnected)
    );
    assert_eq!(responder.log().last(), Some(&BleEvent::PeerDisconnect));
    assert_eq!(responder.read(&ssid), Err(BleError::NotConnected));

    // Reconnect and write the advertised key: subsequent 128-bit reads and writes succeed.
    responder.connect();
    responder.discover_services().unwrap();
    responder.write(&pairing_key, PAIRING_KEY_BYTES).unwrap();
    assert_eq!(responder.read(&ssid).unwrap(), b"FUJIFILM-X-A7-1361\0");
    responder.write(&device_name, b"host\0").unwrap();
    responder.write(&proto_version, &[0x02, 0x00]).unwrap();

    // Wrong key after a right key on the same connection still drops the link.
    assert_eq!(
        responder.write(&pairing_key, &[0xff, 0xff, 0xff, 0xff]),
        Err(BleError::PeerDisconnected)
    );
    assert_eq!(responder.read(&ssid), Err(BleError::NotConnected));
}

#[test]
fn xa7_pairing_key_gate_blocks_128_bit_reads_allows_serial_and_manufacturer_and_att_errors_model() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let serial = uuid(ble, "protectedSerialString");
    let ssid = uuid(ble, "cameraSSIDNameString");
    let mut responder = xa7_gated_responder(ble);

    responder.connect();
    responder.discover_services().unwrap();

    // 0x2A25 (serial) and 0x2A29 (manufacturer) are readable with no key.
    assert_eq!(responder.read(&serial).unwrap(), b"9AB12345\0");
    assert_eq!(responder.read(MANUFACTURER_NAME).unwrap(), b"FUJIFILM");

    // 0x2A24 (model number) returns ATT error 0x80 and keeps the link open.
    assert_eq!(
        responder.read(MODEL_NUMBER),
        Err(BleError::AttError {
            uuid: MODEL_NUMBER.to_string(),
            code: 0x80,
        })
    );
    assert_eq!(responder.read(&serial).unwrap(), b"9AB12345\0");

    // Reading a 128-bit characteristic (SSID) with no key drops the link.
    assert_eq!(responder.read(&ssid), Err(BleError::PeerDisconnected));
    assert_eq!(responder.read(&serial), Err(BleError::NotConnected));
}

#[test]
fn xa7_pairing_key_gate_resets_per_connection_on_reconnect() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let pairing_key = uuid(ble, "pairingKey");
    let ssid = uuid(ble, "cameraSSIDNameString");
    let mut responder = xa7_gated_responder(ble);

    responder.connect();
    responder.discover_services().unwrap();
    responder.write(&pairing_key, PAIRING_KEY_BYTES).unwrap();
    assert_eq!(responder.read(&ssid).unwrap(), b"FUJIFILM-X-A7-1361\0");

    // A new connection resets the gate to locked.
    responder.connect();
    responder.discover_services().unwrap();
    assert_eq!(responder.read(&ssid), Err(BleError::PeerDisconnected));
}

#[test]
fn xa7_ap_launch_fails_when_pairing_key_is_wrong() {
    let view = xa7();
    let ble = view.ble.as_ref().unwrap();
    let steps = &ble
        .establishment("legacy-app-establish-wifi-ap")
        .unwrap()
        .steps;
    let mut responder = responder(ble, vec![vec![1, 0]]);
    let wrong_scope = BTreeMap::from([("pairingKeyBytes".to_string(), "ffffffff".to_string())]);
    let params = BTreeMap::from([("launchMode".to_string(), "1".to_string())]);
    let Err(error) = walk_establishment(
        &mut responder,
        steps,
        &wrong_scope,
        &BTreeMap::new(),
        &params,
    ) else {
        panic!("wrong pairing key must fail AP launch");
    };
    assert_eq!(error.step, "steps[2].bleWrite");
    assert_eq!(responder.log().last(), Some(&BleEvent::PeerDisconnect));
}
