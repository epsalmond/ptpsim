//! #91 acceptance: warm-resume reconnect of an already-paired camera without
//! re-entering pairing mode. Legacy cameras replay the persisted
//! `pairingKeyBytes` and `deviceNameString` without reading the bond trigger or
//! touching `deviceIdentificationNumber`. RED cameras authenticate by reading
//! and echoing `deviceIdentificationNumber` (`id | 0x20000000`), reading
//! `protectedSerialString`, and writing a NUL-terminated `deviceNameString`
//! without writing `pairingKey`.
//!

use std::collections::BTreeMap;
use std::path::PathBuf;

use camera_config::index::eval::{self, BleAdvertFacts};
use camera_config::index::{
    CccdMode, Encoding, FamilyBleBlock, ModelView, ResolvedManufacturerIndex, Signature,
};
use camera_sim::{walk_establishment, BleEvent, BleResponder};

fn data(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

fn gfx100ii() -> ModelView {
    ResolvedManufacturerIndex::from_yaml(&data("fuji/index.yaml"))
        .expect("fuji/index.yaml loads")
        .models
        .into_iter()
        .find(|m| m.id == "gfx100ii")
        .expect("gfx100ii present")
}

fn uuid(ble: &FamilyBleBlock, name: &str) -> String {
    ble.gatt
        .get(name)
        .unwrap_or_else(|| panic!("gatt name {name} in catalog"))
        .clone()
}

/// First-pair recognition — the source of the identity the host persists and
/// later re-seeds on a warm resume.
fn recognize(
    view: &ModelView,
    facts: &BleAdvertFacts,
) -> (BTreeMap<String, String>, BTreeMap<String, Encoding>) {
    for (_name, sig) in &view.signatures {
        let Signature::BleAdvert(sig) = sig else {
            continue;
        };
        if sig.discoverable && eval::advert_matches(sig, facts) {
            return (
                eval::advert_scope(sig, facts).into_iter().collect(),
                eval::advert_capture_encodings(sig).into_iter().collect(),
            );
        }
    }
    panic!("no signature matched the synthetic advert");
}

fn legacy_facts(ble: &FamilyBleBlock) -> BleAdvertFacts {
    BleAdvertFacts {
        service_uuids: vec![ble.advert.service_uuids["fileTransfer"].clone()],
        manufacturer_data: Some((
            ble.advert.manufacturer_company_id.expect("company id"),
            vec![0x02, 0x44, 0x73, 0x2a, 0x80],
        )),
        local_name: Some("GFX100 II".to_string()),
        ..Default::default()
    }
}

fn red_facts(ble: &FamilyBleBlock) -> BleAdvertFacts {
    BleAdvertFacts {
        service_uuids: vec!["123D8F06-62A1-4935-9322-833C531EE225".to_string()],
        manufacturer_data: Some((
            ble.advert.manufacturer_company_id.expect("company id"),
            vec![0x01, b'A', b'B', b'C', b'D', b'E'],
        )),
        local_name: Some("GFX100 II".to_string()),
        ..Default::default()
    }
}

const FIRST_ROUND: [&str; 4] = [
    "apState",
    "transferState",
    "dateSyncState",
    "locationSyncState",
];
const SECOND_ROUND: [&str; 9] = [
    "remoteBootSetting",
    "cameraSSIDNameString",
    "loggingSetting",
    "cameraVitalState",
    "locationSyncSetting",
    "imageResizeRate",
    "imageResizeSetting",
    "iptcSetting",
    "locationSyncCycle",
];

fn runtime_params() -> BTreeMap<String, String> {
    BTreeMap::from([("terminalName".to_string(), "iphone".to_string())])
}

/// The exact warm-resume order: connect, replay the cached pairing key, re-assert
/// the device name, then both CCCD rounds with the transferState read between.
/// The bond-trigger read and RED id echo are absent by construction (not in the
/// expected vec) — that absence IS the reconnect-vs-pair contract.
fn assert_reconnect_order(ble: &FamilyBleBlock, log: &[BleEvent], pairing_key: Vec<u8>) {
    let mut expected: Vec<BleEvent> = vec![
        BleEvent::Connect,
        BleEvent::DiscoverServices,
        BleEvent::Write {
            uuid: uuid(ble, "pairingKey"),
            value: pairing_key,
        },
        BleEvent::Write {
            uuid: uuid(ble, "deviceNameString"),
            value: b"iphone".to_vec(),
        },
    ];
    for name in FIRST_ROUND {
        expected.push(BleEvent::Subscribe {
            uuid: uuid(ble, name),
            mode: CccdMode::Notify,
        });
    }
    expected.push(BleEvent::Read {
        uuid: uuid(ble, "transferState"),
    });
    for name in SECOND_ROUND {
        expected.push(BleEvent::Subscribe {
            uuid: uuid(ble, name),
            mode: CccdMode::Notify,
        });
    }
    assert_eq!(
        log, expected,
        "reconnect must replay the key + re-subscribe, with NO bond-read and NO RED echo"
    );
}

#[test]
fn reconnect_replays_the_cached_key_and_skips_pairing_mode() {
    let view = gfx100ii();
    let ble = view.ble.as_ref().unwrap();
    // The host persisted first-pair's captured identity and re-seeds it.
    let (scope, encodings) = recognize(&view, &legacy_facts(ble));

    let mut responder = BleResponder::new(ble.gatt.values().cloned())
        .serve_read(&uuid(ble, "transferState"), &[0x00]);
    let outcome = walk_establishment(
        &mut responder,
        &ble.establishment("ble-reconnect").unwrap().steps,
        &scope,
        &encodings,
        &runtime_params(),
    )
    .expect("the reconnect plan completes");

    // Exact warm-resume order (replayed key, no bond-trigger read, no RED echo).
    assert_reconnect_order(ble, responder.log(), vec![0x44, 0x73, 0x2a, 0x80]);

    // The protected-serial bond trigger is never read on a warm resume.
    let serial = uuid(ble, "protectedSerialString");
    assert!(
        responder.written(&serial).is_empty(),
        "no bond-trigger interaction",
    );
    assert!(
        !responder
            .log()
            .iter()
            .any(|e| matches!(e, BleEvent::Read { uuid: u } if *u == serial)),
        "the protected-serial bond read is absent on reconnect",
    );
    // The RED id-number characteristic is never touched (camera caches it).
    assert!(
        responder
            .written(&uuid(ble, "deviceIdentificationNumber"))
            .is_empty(),
        "no RED id-number echo on reconnect",
    );
    // Both CCCD rounds re-ran in full.
    assert_eq!(responder.subscribed().len(), 13);
    assert_eq!(
        outcome.scope.get("transferState").map(String::as_str),
        Some("00")
    );
}

#[test]
fn red_reconnect_authenticates_with_id_number_echo_without_pairing_key() {
    // RED warm reconnect does not write legacy pairingKey. It reads
    // deviceIdentificationNumber, echoes (id | 0x20000000), reads
    // protectedSerialString, writes NUL-terminated deviceNameString, and runs
    // both CCCD rounds.
    let view = gfx100ii();
    let ble = view.ble.as_ref().unwrap();
    let (scope, encodings) = recognize(&view, &red_facts(ble));

    let mut responder = BleResponder::new(ble.gatt.values().cloned())
        .serve_read(
            &uuid(ble, "deviceIdentificationNumber"),
            &0x1234_5678u32.to_le_bytes(),
        )
        .serve_read(&uuid(ble, "protectedSerialString"), b"FF123456")
        .serve_read(&uuid(ble, "transferState"), &[0x00]);
    let outcome = walk_establishment(
        &mut responder,
        &ble.establishment("ble-reconnect").unwrap().steps,
        &scope,
        &encodings,
        &runtime_params(),
    )
    .expect("the RED reconnect plan completes");

    assert!(
        responder.written(&uuid(ble, "pairingKey")).is_empty(),
        "RED reconnect must not write legacy pairingKey"
    );
    assert_eq!(
        outcome.scope.get("idNumber").map(String::as_str),
        Some("305419896")
    );
    assert_eq!(
        outcome.scope.get("cameraSerial").map(String::as_str),
        Some("4646313233343536")
    );
    assert_eq!(
        outcome.scope.get("transferState").map(String::as_str),
        Some("00")
    );

    let mut expected: Vec<BleEvent> = vec![
        BleEvent::Connect,
        BleEvent::DiscoverServices,
        BleEvent::Read {
            uuid: uuid(ble, "deviceIdentificationNumber"),
        },
        BleEvent::Write {
            uuid: uuid(ble, "deviceIdentificationNumber"),
            value: 0x3234_5678u32.to_le_bytes().to_vec(),
        },
        BleEvent::Read {
            uuid: uuid(ble, "protectedSerialString"),
        },
        BleEvent::Write {
            uuid: uuid(ble, "deviceNameString"),
            value: b"iphone\0".to_vec(),
        },
    ];
    for name in FIRST_ROUND {
        expected.push(BleEvent::Subscribe {
            uuid: uuid(ble, name),
            mode: CccdMode::Notify,
        });
    }
    expected.push(BleEvent::Read {
        uuid: uuid(ble, "transferState"),
    });
    for name in SECOND_ROUND {
        expected.push(BleEvent::Subscribe {
            uuid: uuid(ble, name),
            mode: CccdMode::Notify,
        });
    }
    assert_eq!(
        responder.log(),
        expected,
        "RED reconnect must read+echo deviceIdentificationNumber and write NUL-terminated name"
    );
}

#[test]
fn unbound_style_falls_back_to_legacy_reconnect_wire_order() {
    // ble-reconnect's style check declares tolerant: true so an unbound style
    // selects the legacy else: branch (pairingKey + un-terminated name) and
    // never touches deviceIdentificationNumber.
    let view = gfx100ii();
    let ble = view.ble.as_ref().unwrap();
    let (mut scope, encodings) = recognize(&view, &legacy_facts(ble));
    assert_eq!(scope.remove("style").as_deref(), Some("legacy"));

    let id_uuid = uuid(ble, "deviceIdentificationNumber");
    let mut responder = BleResponder::new(ble.gatt.values().cloned())
        .serve_read(&id_uuid, &0x1234_5678u32.to_le_bytes())
        .serve_read(&uuid(ble, "protectedSerialString"), b"FF123456")
        .serve_read(&uuid(ble, "transferState"), &[0x00]);
    let outcome = walk_establishment(
        &mut responder,
        &ble.establishment("ble-reconnect").unwrap().steps,
        &scope,
        &encodings,
        &runtime_params(),
    )
    .expect("unbound style falls back to legacy reconnect");

    assert_reconnect_order(ble, responder.log(), vec![0x44, 0x73, 0x2a, 0x80]);
    assert!(
        !responder.log().iter().any(|e| matches!(
            e,
            BleEvent::Read { uuid: u } | BleEvent::Write { uuid: u, .. } if *u == id_uuid
        )),
        "deviceIdentificationNumber must never be read or written when style is unbound"
    );
    assert!(!outcome.scope.contains_key("idNumber"));
}
