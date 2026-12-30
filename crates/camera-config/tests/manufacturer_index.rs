//! Manufacturer-index loader contract tests (plan §2.3 + §11).
//!
//! Exercises the schema additions in `crates/camera-config` against the
//! real `packages/camera-config-data/fuji/index.yaml` plus synthetic fixtures
//! for each validation rule. Order of tests follows the contract list in
//! §11 so a reviewer can pair-read.

use std::collections::BTreeMap;
use std::path::PathBuf;

use camera_config::error::ConfigError;
use camera_config::index::eval::{advert_matches, BleAdvertFacts};
use camera_config::index::{
    AdvertByteSource, AdvertPredicate, AwaitSource, BleNotifyUntil, CccdMode, Confidence, Encoding,
    PredicateOp, ReconnectDisposition, ResolvedManufacturerIndex, SessionOpenPolicy, Signature,
    Step, StepConfirmation, StepValue, Transform, WifiHandoffPolicy, WifiJoinExpiryPolicy,
    WifiJoinPolicy,
};
use camera_config::ConfigStore;

fn data(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

fn real_index() -> ResolvedManufacturerIndex {
    ResolvedManufacturerIndex::from_yaml(&data("fuji/index.yaml")).expect("fuji/index.yaml loads")
}

/// Every body the real Fuji index declares — extend here when a model lands.
fn real_fuji_bodies() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("gfx100ii".to_string(), data("fuji/gfx100ii/gfx100ii.yaml")),
        ("xa7".to_string(), data("fuji/xa7/xa7.yaml")),
        (
            "fuji-generic".to_string(),
            data("fuji/fuji-generic/fuji-generic.yaml"),
        ),
    ])
}

#[test]
fn reestablishment_bindings_must_match_the_resolved_plan() {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let body = original.replace(
        "params: { launchMode: \"3\" }",
        "params: { wrongLaunchMode: \"3\" }",
    );
    assert_ne!(body, original, "fixture replacement must find the binding");
    let mut bodies = real_fuji_bodies();
    bodies.insert("gfx100ii".to_string(), body);
    let error = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), bodies)
        .expect_err("mismatched establishment parameters must fail store loading");
    assert!(
        matches!(error, ConfigError::Validation { ref message, .. } if message.contains("do not exactly match")),
        "got: {error}"
    );
}

// ---------------------------------------------------------------------------
// §11.9 inheritance
// ---------------------------------------------------------------------------

#[test]
fn family_ble_block_merges_into_gfx100ii_view() {
    let idx = real_index();
    let gfx = idx
        .models
        .iter()
        .find(|m| m.id == "gfx100ii")
        .expect("gfx100ii is in the index");
    let ble = gfx
        .ble
        .as_ref()
        .expect("inherits the fuji family ble block");
    // GATT catalog inherited verbatim.
    assert_eq!(
        ble.gatt.get("pairingKey").map(String::as_str),
        Some("ABA356EB-9633-4E60-B73F-F52516DBD671"),
    );
    assert_eq!(
        ble.gatt.get("deviceNameString").map(String::as_str),
        Some("85B9163E-62D1-49FF-A6F5-054B4630D4A1"),
    );
    assert_eq!(
        ble.gatt
            .get("deviceIdentificationNumber")
            .map(String::as_str),
        Some("F557D96B-8284-4667-8793-B971C1DECA2A"),
    );
    // Advert constants inherited.
    assert_eq!(ble.advert.manufacturer_company_id, Some(0x04D8));
    assert_eq!(
        ble.advert
            .service_uuids
            .get("fileTransfer")
            .map(String::as_str),
        Some("AF854C2E-B214-458E-97E2-912C4ECF2CB8"),
    );
    // Establishment plan inherited.
    assert_eq!(ble.establishment("ble-pair").unwrap().mechanism, "ble-pair");
    assert!(
        ble.establishment("ble-pair").unwrap().steps.len() >= 4,
        "establishment carries the multi-step pair flow"
    );
}

#[test]
fn xa7_loads_before_the_unchanged_family_fallback() {
    let idx = real_index();
    let ids = idx
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["gfx100ii", "xa7", "fuji-generic"]);

    let xa7 = idx.models.iter().find(|model| model.id == "xa7").unwrap();
    let ble = xa7.ble.as_ref().expect("X-A7 inherits the Fuji BLE block");
    assert_eq!(
        ble.establishment("legacy-app-pair")
            .expect("legacy app registration")
            .steps
            .len(),
        29
    );
    assert!(
        idx.models
            .iter()
            .find(|model| model.id == "fuji-generic")
            .expect("family fallback remains present")
            .fallback
    );
}

#[test]
fn family_ble_actions_and_gatt_catalog_load() {
    let idx = real_index();
    let ble = idx.models[0].ble.as_ref().expect("Fuji family BLE block");
    for action in [
        "remote-shutter",
        "write-time",
        "write-gps",
        "auto-transfer-size-original",
        "auto-transfer-size-s",
        "auto-transfer-size-xs",
        "legacy-app-movie-record",
        "settings-backup",
        "settings-restore",
    ] {
        assert!(ble.action(action).is_some(), "missing action {action}");
    }
    for gatt in [
        "shootingRequest",
        "movieRecordRequest",
        "utcAndTimezone",
        "locationAndSpeed",
        "backupRequest",
        "restoreRequest",
        "fileTransactionState",
        "backupState",
        "restoreState",
        "fileInformation",
        "filePartialSize",
        "fileTransferIndex",
        "filePartialData",
        "fileTransferResult",
        "settingsKeepAlive",
    ] {
        assert!(ble.gatt.contains_key(gatt), "missing GATT key {gatt}");
    }
    assert!(!ble.gatt.contains_key("dateSyncRequest"));
}

#[test]
fn reconnect_routes_fail_closed_at_index_load() {
    let original = data("fuji/index.yaml");

    let zero_timeout = original.replacen("scanTimeoutMs: 60000", "scanTimeoutMs: 0", 1);
    let error = ResolvedManufacturerIndex::from_yaml(&zero_timeout)
        .expect_err("a zero reconnect scan window must fail");
    assert!(error.to_string().contains("must be greater than zero"));

    let unknown_plan = original.replacen(
        "mechanism: ble-wake\n          identity:",
        "mechanism: missing-wake\n          identity:",
        1,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&unknown_plan)
        .expect_err("an unknown reconnect plan must fail");
    assert!(error
        .to_string()
        .contains("unknown establishment 'missing-wake'"));

    let unknown_identity =
        original.replacen("identity: [pairingKeyBytes]", "identity: [notCaptured]", 1);
    let error = ResolvedManufacturerIndex::from_yaml(&unknown_identity)
        .expect_err("an identity absent from signature scope must fail");
    assert!(error
        .to_string()
        .contains("identity key 'notCaptured' is not captured or scoped"));
}

// ---------------------------------------------------------------------------
// §11.3 GATT-name → UUID at index-build
// ---------------------------------------------------------------------------

#[test]
fn gatt_symbolic_names_in_steps_become_uuids() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let steps = &gfx
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-pair")
        .unwrap()
        .steps;

    fn collect_steps<'a>(steps: &'a [Step], out: &mut Vec<&'a Step>) {
        for s in steps {
            out.push(s);
            if let Step::If(branch) = s {
                collect_steps(&branch.then, out);
                collect_steps(&branch.else_branch, out);
            }
        }
    }
    let mut all = Vec::new();
    collect_steps(steps, &mut all);

    // Legacy bond-trigger read on protectedSerialString inside step 2 else branch.
    let read_serial = all
        .iter()
        .find_map(|s| match s {
            Step::BleRead(r) if r.capture_as == "cameraSerial" && r.opts.retries == 20 => Some(r),
            _ => None,
        })
        .expect("legacy bleRead on protectedSerialString");
    assert_eq!(read_serial.gatt, "00002A25-0000-1000-8000-00805F9B34FB");
    assert_eq!(read_serial.encoding, Encoding::Bytes);
    assert!(read_serial.opts.tolerant);
    assert_eq!(read_serial.opts.retries, 20);
    assert_eq!(read_serial.opts.retry_delay_ms, 1000);

    // Legacy bleWrite of pairing key resolves to ABA356EB-... .
    let write_pk = all
        .iter()
        .find_map(|s| match s {
            Step::BleWrite(w) if matches!(&w.value, StepValue::Captured { captured, .. } if captured == "pairingKeyBytes") => Some(w),
            _ => None,
        })
        .expect("bleWrite of pairingKeyBytes");
    assert_eq!(write_pk.gatt, "ABA356EB-9633-4E60-B73F-F52516DBD671");
}

#[test]
fn gatt_symbolic_names_inside_if_branches_also_resolve() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let steps = &gfx
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-pair")
        .unwrap()
        .steps;
    let ifs: Vec<_> = steps
        .iter()
        .filter_map(|s| match s {
            Step::If(i) => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(
        ifs.len(),
        2,
        "two if: blocks (bond trigger and post-bond registration)"
    );
    for branch in &ifs {
        assert_eq!(branch.condition.field, "style");
        assert_eq!(branch.condition.op, PredicateOp::Eq);
        assert_eq!(branch.condition.value, "red");
        assert!(
            branch.tolerant,
            "the if-block tolerates absent fields (§11.6)"
        );
    }

    fn gatt_uuids(branch_steps: &[Step]) -> Vec<&str> {
        branch_steps
            .iter()
            .filter_map(|s| match s {
                Step::BleRead(r) => Some(r.gatt.as_str()),
                Step::BleWrite(w) => Some(w.gatt.as_str()),
                _ => None,
            })
            .collect()
    }

    // Bond-trigger if: RED writes deviceNameString then reads deviceIdentificationNumber;
    // legacy reads protectedSerialString.
    assert_eq!(
        gatt_uuids(&ifs[0].then),
        vec![
            "85B9163E-62D1-49FF-A6F5-054B4630D4A1",
            "F557D96B-8284-4667-8793-B971C1DECA2A",
        ]
    );
    assert_eq!(
        gatt_uuids(&ifs[0].else_branch),
        vec!["00002A25-0000-1000-8000-00805F9B34FB"]
    );

    // Registration if: RED echoes deviceIdentificationNumber, reads protectedSerialString,
    // and writes deviceNameString; legacy writes pairingKey and deviceNameString.
    assert_eq!(
        gatt_uuids(&ifs[1].then),
        vec![
            "F557D96B-8284-4667-8793-B971C1DECA2A",
            "00002A25-0000-1000-8000-00805F9B34FB",
            "85B9163E-62D1-49FF-A6F5-054B4630D4A1",
        ]
    );
    assert_eq!(
        gatt_uuids(&ifs[1].else_branch),
        vec![
            "ABA356EB-9633-4E60-B73F-F52516DBD671",
            "85B9163E-62D1-49FF-A6F5-054B4630D4A1",
        ]
    );
}

fn confirmation_index(steps: &str, top_level_step_count: usize) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        status: "00002A25-0000-1000-8000-00805F9B34FB"
      establishments:
        pair:
          mechanism: pair
          activities:
            - {{ id: camera.test.confirm, version: 1, displayRole: confirmingPairing, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: {{ sequence: steps, startStep: 0, endStepExclusive: {top_level_step_count} }} }}
          steps:
{steps}
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#
    )
}

#[test]
fn chunk_checksum_policy_is_optional_and_closed() {
    use camera_config::index::ChunkChecksum;
    let step = "            - bleWriteChunk:\n                source: blob\n                index: idx\n                size: 120\n                gatt: status\n                frame: [{ field: index, encoding: u16-le }, { field: length, encoding: u32-le }]\n                sentinelIndex: 65535";
    let index = confirmation_index(step, 1);
    let loaded = ResolvedManufacturerIndex::from_yaml(&index).unwrap();
    let Step::BleWriteChunk(chunk) = &loaded.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("pair")
        .unwrap()
        .steps[0]
    else {
        panic!("chunk step")
    };
    assert_eq!(chunk.checksum, None);
    assert_eq!(
        chunk.encode_chunk(&[], 65535).unwrap(),
        [255, 255, 0, 0, 0, 0]
    );
    let enabled = format!("{step}\n                checksum: sourceSum16Le");
    let index = confirmation_index(&enabled, 1);
    let loaded = ResolvedManufacturerIndex::from_yaml(&index).unwrap();
    let Step::BleWriteChunk(chunk) = &loaded.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("pair")
        .unwrap()
        .steps[0]
    else {
        panic!("chunk step")
    };
    assert_eq!(chunk.checksum, Some(ChunkChecksum::SourceSum16Le));
    assert!(chunk.encode_chunk(&[], 65535).is_err());
    for bad in [
        enabled.replace("sourceSum16Le", "crc16"),
        enabled.replace("size: 120", "size: 0"),
        enabled.replace("size: 120", "size: 1"),
        enabled.replace("size: 120", "size: 4294967295"),
        enabled.replace("65535", "65534"),
        enabled.replace("u16-le", "u16-be"),
        enabled.replace("field: length", "field: index"),
        enabled.replace("u32-le", "u16-le"),
    ] {
        assert!(
            ResolvedManufacturerIndex::from_yaml(&confirmation_index(&bad, 1)).is_err(),
            "accepted {bad}"
        );
    }
    // Existing manifests still load with the policy absent everywhere.
    for model in real_index().models {
        if let Some(ble) = model.ble {
            for action in ble.actions.values() {
                fn check(step: &Step) {
                    match step {
                        Step::BleWriteChunk(chunk) => assert_eq!(chunk.checksum, None),
                        Step::BleAwaitUntil(await_step) => {
                            await_step.on_each.iter().for_each(check)
                        }
                        Step::If(branch) => branch
                            .then
                            .iter()
                            .chain(&branch.else_branch)
                            .for_each(check),
                        _ => {}
                    }
                }
                action.steps.iter().for_each(check);
            }
        }
    }
}

#[test]
fn registration_confirmation_marker_parses_on_signal_step_and_nested_if() {
    let idx = real_index();
    let pair = idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-pair")
        .unwrap();
    let anchor = pair
        .steps
        .iter()
        .find_map(|step| match step {
            Step::BleRead(read) if read.capture_as == "transferState" => Some(read),
            _ => None,
        })
        .expect("Fuji ble-pair declares the post-CCCD read");
    assert_eq!(anchor.opts.confirms, Some(StepConfirmation::Registration));

    let nested = confirmation_index(
        "            - if:\n                condition: { style: { eq: legacy } }\n                tolerant: true\n                then:\n                  - bleRead: { gatt: status, encoding: bytes, captureAs: status, confirms: registration }",
        1,
    );
    ResolvedManufacturerIndex::from_yaml(&nested)
        .expect("a signal-bearing confirmation inside a one-shot if branch is legal");
}

#[test]
fn registration_confirmation_marker_rejects_illegal_verb_and_duplicates() {
    let illegal = confirmation_index(
        "            - bleWrite: { gatt: status, value: { literal: 00 }, confirms: registration }",
        1,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&illegal)
        .expect_err("a write cannot be a registration confirmation signal");
    assert!(
        error
            .to_string()
            .contains("confirms is allowed only on one-shot establishment bleRead"),
        "got: {error}"
    );

    let control_flow = confirmation_index(
        "            - if: { condition: { style: { eq: legacy } }, confirms: registration }",
        1,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&control_flow)
        .expect_err("a control-flow step cannot carry a confirmation marker");
    assert!(error.to_string().contains("confirms"), "got: {error}");

    let duplicate = confirmation_index(
        "            - bleRead: { gatt: status, encoding: bytes, captureAs: first, confirms: registration }\n            - bleNotify: { gatt: status, until: any, timeoutMs: 1, confirms: registration }",
        2,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&duplicate)
        .expect_err("an establishment may declare at most one confirmation marker");
    assert!(
        error
            .to_string()
            .contains("duplicate establishment confirmation marker"),
        "got: {error}"
    );
}

#[test]
fn undefined_gatt_name_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        knownChar: "00002A25-0000-1000-8000-00805F9B34FB"
      advert:
        manufacturerCompanyId: 0x1234
      establishments:
        test:
          mechanism: test
          steps:
            - bleRead: { gatt: notDeclared, encoding: bytes, captureAs: x }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("undefined gatt symbolic name 'notDeclared'"),
        "got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// §11.1 static template refs
// ---------------------------------------------------------------------------

#[test]
fn static_path_refs_substitute_in_signatures() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let (name, sig) = gfx
        .signatures
        .iter()
        .find(|(name, _)| name == "bleLegacyAdvert")
        .unwrap();
    assert_eq!(name, "bleLegacyAdvert");
    let Signature::BleAdvert(sig) = sig else {
        panic!("expected BLE signature");
    };
    // The legacy require is all-of [manufacturerData, serviceUuids, localName guard]
    // with template refs resolved to literals.
    let AdvertPredicate::All(children) = &sig.require else {
        panic!("expected all-of predicate, got {:?}", sig.require);
    };
    assert_eq!(children.len(), 3);
    // "{ble.advert.manufacturerCompanyId}" resolved to 0x04D8 = 1240.
    let AdvertPredicate::ManufacturerData(m) = &children[0] else {
        panic!("expected manufacturerData first, got {:?}", children[0]);
    };
    assert_eq!(m.company_id, Some(0x04D8));
    assert_eq!(m.payload.min_length, Some(5));
    // "{ble.advert.serviceUuids.fileTransfer}" resolved to the real UUID.
    let AdvertPredicate::ServiceUuids { contains } = &children[1] else {
        panic!("expected serviceUuids second, got {:?}", children[1]);
    };
    assert_eq!(contains, "AF854C2E-B214-458E-97E2-912C4ECF2CB8");
    let AdvertPredicate::Any(names) = &children[2] else {
        panic!("expected localName any-guard third, got {:?}", children[2]);
    };
    assert_eq!(names.len(), 2);
}

#[test]
fn awake_legacy_signature_uses_local_name_identity_without_fuji_mfg_data() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let Signature::BleAdvert(sig) = &gfx
        .signatures
        .iter()
        .find(|(name, _)| name == "bleAwakeLegacyAdvert")
        .unwrap()
        .1
    else {
        panic!("expected BLE signature");
    };
    let AdvertPredicate::All(children) = &sig.require else {
        panic!("expected all-of predicate, got {:?}", sig.require);
    };
    assert_eq!(children.len(), 3);
    assert!(matches!(
        &children[0],
        AdvertPredicate::ServiceUuids { contains }
            if contains == "AF854C2E-B214-458E-97E2-912C4ECF2CB8"
    ));
    assert!(matches!(
        &children[1],
        AdvertPredicate::LocalName(name)
            if name.contains.as_deref() == Some("GFX100II-")
    ));
    let AdvertPredicate::Not(no_fuji_mfg) = &children[2] else {
        panic!("expected negated manufacturer-data predicate");
    };
    assert!(matches!(
        &**no_fuji_mfg,
        AdvertPredicate::ManufacturerData(mfg) if mfg.company_id == Some(0x04D8)
    ));

    assert!(!sig.discoverable);
    assert_eq!(sig.capture.len(), 1);
    let capture = &sig.capture[0];
    assert_eq!(capture.source, AdvertByteSource::LocalName);
    assert_eq!(capture.at, 0);
    assert_eq!(capture.length, Some(4));
    assert_eq!(capture.encoding, Encoding::Ascii);
    assert_eq!(capture.name, "shortSerial");
    assert_eq!(sig.scope.get("style").map(String::as_str), Some("legacy"));

    let reconnect = sig.reconnect.as_ref().expect("awake route reconnects");
    assert!(matches!(reconnect.disposition, ReconnectDisposition::Ready));
    assert_eq!(reconnect.mechanism, "ble-reconnect");
    assert_eq!(reconnect.identity, ["shortSerial"]);

    let Signature::BleAdvert(pairing) = &gfx
        .signatures
        .iter()
        .find(|(name, _)| name == "bleLegacyAdvert")
        .unwrap()
        .1
    else {
        panic!("expected BLE signature");
    };
    assert!(pairing.discoverable);
    assert!(pairing.reconnect.is_none());
}

#[test]
fn unresolved_template_ref_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      advert:
        manufacturerCompanyId: 0x1234
      establishments: { test: { mechanism: test, steps: [] } }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
    signatures:
      bad:
        kind: bleAdvert
        require:
          manufacturerData:
            companyId: "{ble.advert.doesNotExist}"
            minLength: 1
        suggests: { connection: ble, confidence: high }
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("unresolved static ref"), "got: {msg}");
}

#[test]
fn embedded_template_ref_is_rejected() {
    // Only whole-string `"{path}"` substitutions are supported (§11.1).
    // `"prefix{path}suffix"` is a YAML-author error.
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      advert:
        manufacturerCompanyId: 0x1234
      establishments: { test: { mechanism: test, steps: [] } }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
    signatures:
      bad:
        kind: bleAdvert
        require:
          serviceUuids:
            contains: "prefix-{ble.advert.manufacturerCompanyId}-suffix"
        suggests: { connection: ble, confidence: high }
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("embedded '{...}'"), "got: {msg}");
}

// ---------------------------------------------------------------------------
// §11.7 signature precedence (file-declaration order)
// ---------------------------------------------------------------------------

#[test]
fn signatures_preserve_file_declaration_order() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let names: Vec<&str> = gfx.signatures.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "pcssGfx100ii",
            "bleStartupLegacyAdvert",
            "bleStartupRedAdvert",
            "bleAwakeRedAdvert",
            "bleAwakeLegacyAdvert",
            "bleLegacyAdvert",
            "bleRedAdvert",
        ],
        "protocol-local signatures retain their authored precedence (§11.7)",
    );
}

// ---------------------------------------------------------------------------
// §11.10 fail-fast loader contract
// ---------------------------------------------------------------------------

#[test]
fn unknown_family_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families: {}
models:
  - id: tm1
    displayName: "Test"
    inherits: [doesNotExist]
    manifest: tm1.yaml
"#;
    match ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err() {
        ConfigError::UnknownFamily {
            model_id,
            family_id,
        } => {
            assert_eq!(model_id, "tm1");
            assert_eq!(family_id, "doesNotExist");
        }
        other => panic!("expected UnknownFamily, got {other:?}"),
    }
}

#[test]
fn missing_model_body_is_a_load_error() {
    // Real index references gfx100ii; supply an empty bodies map.
    let err = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), BTreeMap::new())
        .unwrap_err();
    match err {
        ConfigError::MissingModelBody { id } => assert_eq!(id, "gfx100ii"),
        other => panic!("expected MissingModelBody, got {other:?}"),
    }
}

#[test]
fn malformed_model_body_is_a_load_error() {
    let mut bodies = BTreeMap::new();
    bodies.insert(
        "gfx100ii".to_string(),
        "schema: [not, a, mapping]".to_string(),
    );
    let err = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), bodies).unwrap_err();
    match err {
        ConfigError::BodyParse { id, .. } => assert_eq!(id, "gfx100ii"),
        other => panic!("expected BodyParse, got {other:?}"),
    }
}

#[test]
fn body_with_wrong_schema_is_a_load_error() {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let body = original.replacen("camera-config/v1", "camera-config/v999", 1);
    assert_ne!(body, original, "fixture replacement must update the schema");
    let mut bodies = real_fuji_bodies();
    bodies.insert("gfx100ii".to_string(), body);

    let error = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), bodies)
        .expect_err("unsupported body schema must fail store loading");
    assert!(
        matches!(
            error,
            ConfigError::Validation { ref path, .. } if path == "models.gfx100ii.schema"
        ),
        "got: {error}"
    );
}

#[test]
fn body_pcss_camera_name_must_match_resolved_index_signature() {
    let index =
        data("fuji/index.yaml").replacen("cameraName: \"GFX100 II\"", "cameraName: \"A\"", 1);
    let original_body = data("fuji/gfx100ii/gfx100ii.yaml");
    let equal_body = original_body.replacen("cameraName: \"GFX100 II\"", "cameraName: \"A\"", 1);
    assert_ne!(equal_body, original_body, "fixture replacement must apply");
    let mut equal_bodies = real_fuji_bodies();
    equal_bodies.insert("gfx100ii".to_string(), equal_body);
    ConfigStore::from_manufacturer_index(&index, equal_bodies)
        .expect("equal body and resolved signature camera names load");

    let mismatched_body =
        original_body.replacen("cameraName: \"GFX100 II\"", "cameraName: \"B\"", 1);
    assert_ne!(
        mismatched_body, original_body,
        "fixture replacement must apply"
    );
    let mut mismatched_bodies = real_fuji_bodies();
    mismatched_bodies.insert("gfx100ii".to_string(), mismatched_body);
    let error = ConfigStore::from_manufacturer_index(&index, mismatched_bodies)
        .expect_err("different body and resolved signature camera names must fail");
    assert!(
        matches!(
            error,
            ConfigError::Validation { ref path, ref message }
                if path.ends_with("wireless-tether.knock.cameraName")
                    && message.contains("cameraName 'B'")
                    && message.contains("cameraName 'A'")
        ),
        "got: {error}"
    );
}

#[test]
fn unknown_step_verb_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          steps:
            - usbEnumerate: {}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    // The MVP step-verb allowlist rejects `usbEnumerate`. The enum-tagged
    // Step deserializer fails at typed-decode time.
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("usbEnumerate") || msg.contains("variant"),
        "got: {msg}"
    );
}

#[test]
fn singular_family_establishment_field_is_rejected() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      establishment: {}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let error = ResolvedManufacturerIndex::from_yaml(yaml)
        .expect_err("unknown family BLE fields must fail closed");
    assert!(error.to_string().contains("establishment"), "got: {error}");
}

#[test]
fn nikon_lss_steps_parse_resolve_gatt_and_keep_nonce_runtime_sourced() {
    let yaml = r#"
manufacturer: NIKON
families:
  lss:
    ble:
      gatt:
        authentication: "00002000-3DD4-4255-8D62-6DC7B9BD5561"
        connectionConfiguration: "00002004-3DD4-4255-8D62-6DC7B9BD5561"
      establishments:
        pair:
          mechanism: pair
          params: [clientDeviceId, clientNonce]
          activities:
            - { id: camera.test.lss, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 } }
          steps:
            - nikonLssAuthenticate:
                gatt: authentication
                clientDeviceId: { runtime: clientDeviceId, encoding: bytes-raw }
                nonce: { runtime: clientNonce, encoding: bytes-raw }
            - nikonLssReadConnectionConfiguration:
                gatt: connectionConfiguration
                flagsCaptureAs: connectionFlags
                ssidCaptureAs: ssid
                passwordCaptureAs: password
                securityModeCaptureAs: securityMode
                sppMaxLengthCaptureAs: sppMaximumLength
models:
  - id: d850
    displayName: "D850"
    inherits: [lss]
    manifest: d850.yaml
"#;
    let index = ResolvedManufacturerIndex::from_yaml(yaml).expect("LSS schema loads");
    let ble = index.models[0].ble.as_ref().unwrap();
    let steps = &ble.establishments["pair"].steps;
    match &steps[0] {
        Step::NikonLssAuthenticate(step) => {
            assert_eq!(step.gatt, "00002000-3DD4-4255-8D62-6DC7B9BD5561");
            assert_eq!(step.timeout_ms, 10_000);
            assert!(matches!(
                step.nonce,
                StepValue::Runtime {
                    ref runtime,
                    encoding: Some(Encoding::BytesRaw),
                    ..
                } if runtime == "clientNonce"
            ));
        }
        other => panic!("expected Nikon auth step, got {other:?}"),
    }
    match &steps[1] {
        Step::NikonLssReadConnectionConfiguration(step) => {
            assert_eq!(step.gatt, "00002004-3DD4-4255-8D62-6DC7B9BD5561")
        }
        other => panic!("expected Nikon config step, got {other:?}"),
    }
}

#[test]
fn nikon_lss_nonce_cannot_be_manifest_literal() {
    let yaml = r#"
manufacturer: NIKON
families:
  lss:
    ble:
      gatt: { authentication: "00002000-3DD4-4255-8D62-6DC7B9BD5561" }
      establishments:
        pair:
          mechanism: pair
          activities:
            - { id: camera.test.lss, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }
          steps:
            - nikonLssAuthenticate:
                gatt: authentication
                clientDeviceId: { literal: "0001020304050607" }
                nonce: { literal: "08090a0b0c0d0e0f" }
                timeoutMs: 1000
models:
  - id: d850
    displayName: "D850"
    inherits: [lss]
    manifest: d850.yaml
"#;
    let error = ResolvedManufacturerIndex::from_yaml(yaml)
        .expect_err("manifest-baked authentication entropy must fail");
    assert!(
        error.to_string().contains("nonce must use a runtime"),
        "got: {error}"
    );
}

#[test]
fn nikon_lss_authentication_rejects_step_retries_that_would_reuse_nonce() {
    let yaml = r#"
manufacturer: NIKON
families:
  lss:
    ble:
      gatt: { authentication: "00002000-3DD4-4255-8D62-6DC7B9BD5561" }
      establishments:
        pair:
          mechanism: pair
          activities:
            - { id: camera.test.lss, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }
          steps:
            - nikonLssAuthenticate:
                gatt: authentication
                clientDeviceId: { runtime: clientDeviceId, encoding: bytes-raw }
                nonce: { runtime: clientNonce, encoding: bytes-raw }
                retries: 1
models:
  - id: d850
    displayName: "D850"
    inherits: [lss]
    manifest: d850.yaml
"#;
    let error = ResolvedManufacturerIndex::from_yaml(yaml)
        .expect_err("an LSS retry would reuse runtime nonce material");
    assert!(
        error
            .to_string()
            .contains("each attempt requires a fresh runtime nonce"),
        "got: {error}"
    );
}

#[test]
fn nikon_lss_authentication_rejects_repeatable_wrapper_control_flow() {
    let fixture = |step: &str| {
        format!(
            r#"
manufacturer: NIKON
families:
  lss:
    ble:
      gatt:
        authentication: "00002000-3DD4-4255-8D62-6DC7B9BD5561"
        status: "00002001-3DD4-4255-8D62-6DC7B9BD5561"
      establishments:
        pair:
          mechanism: pair
          activities:
            - {{ id: camera.test.lss, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: {{ sequence: steps, startStep: 0, endStepExclusive: 1 }} }}
          steps:
{step}
models:
  - id: d850
    displayName: "D850"
    inherits: [lss]
    manifest: d850.yaml
"#
        )
    };
    let auth = r#"                  - nikonLssAuthenticate:
                      gatt: authentication
                      clientDeviceId: { runtime: clientDeviceId, encoding: bytes-raw }
                      nonce: { runtime: clientNonce, encoding: bytes-raw }"#;
    let retry = format!(
        "            - retry:\n                whenFailure: other\n                retryWhen: {{ state: {{ eq: 1 }} }}\n                maxAttempts: 2\n                steps:\n{auth}"
    );
    let await_on_each = format!(
        "            - bleAwaitUntil:\n                source: {{ read: status }}\n                capture: {{ at: 0, length: 1, encoding: u8, name: state }}\n                until: {{ state: {{ eq: 1 }} }}\n                timeoutMs: 100\n                onEach:\n{auth}"
    );

    for (name, step) in [("retry", retry), ("onEach", await_on_each)] {
        let error = ResolvedManufacturerIndex::from_yaml(&fixture(&step))
            .expect_err("repeatable control flow would reuse the runtime nonce");
        assert!(
            error
                .to_string()
                .contains("cannot appear in repeatable control flow"),
            "{name}: got {error}"
        );
    }
}

#[test]
fn unknown_encoding_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        c: "00002A25-0000-1000-8000-00805F9B34FB"
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          steps:
            - bleRead: { gatt: c, encoding: noSuchEncoding, captureAs: x }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("noSuchEncoding") || msg.contains("variant"),
        "got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// End-to-end load via ConfigStore (P0.2 happy path)
// ---------------------------------------------------------------------------

#[test]
fn config_store_loads_real_fuji_index_with_real_body() {
    let store = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), real_fuji_bodies())
        .expect("loads");
    let index = store.index.as_ref().expect("index populated");
    assert_eq!(index.manufacturer, "FUJIFILM");
    assert_eq!(index.models.len(), 3);
    assert_eq!(index.models[0].id, "gfx100ii");
    assert_eq!(index.models[1].id, "xa7");
    assert_eq!(index.models[2].id, "fuji-generic");
    // The family-baseline model carries the fallback marker; the specific model
    // does not (#311).
    assert!(!index.models[0].fallback);
    assert!(!index.models[1].fallback);
    assert!(index.models[2].fallback);
    // Body lookup works.
    let body = store.body("gfx100ii").expect("body present");
    assert_eq!(body.camera.model, "GFX100 II");
    assert_eq!(
        store.body("xa7").expect("body present").camera.model,
        "X-A7"
    );
    assert_eq!(
        store
            .body("fuji-generic")
            .expect("body present")
            .camera
            .model,
        "Fujifilm camera"
    );
    // Primary manifest is the first model's body.
    assert_eq!(store.manifest.camera.model, "GFX100 II");
}

// ---------------------------------------------------------------------------
// §11.2 encoding allowlist (positive cases)
// ---------------------------------------------------------------------------

#[test]
fn every_authored_encoding_is_in_the_allowlist() {
    // Real index walk: every encoding-field-bearing thing should
    // parse — proves the YAML uses only authorized tokens.
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();

    let mut seen: Vec<Encoding> = Vec::new();
    fn collect(step: &Step, out: &mut Vec<Encoding>) {
        match step {
            Step::BleRead(r) => out.push(r.encoding),
            Step::Acquire(a) => collect(&a.from, out),
            Step::If(i) => {
                for s in &i.then {
                    collect(s, out);
                }
                for s in &i.else_branch {
                    collect(s, out);
                }
            }
            _ => {}
        }
    }
    for s in &gfx
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-pair")
        .unwrap()
        .steps
    {
        collect(s, &mut seen);
    }
    // bytes (protectedSerialString) + u32 (deviceIdentificationNumber).
    assert!(seen.contains(&Encoding::Bytes));
    assert!(seen.contains(&Encoding::U32));
}

// ---------------------------------------------------------------------------
// §11.8 bleNotify until: shape (parse-only — no notify step in MVP YAML)
// ---------------------------------------------------------------------------

#[test]
fn ble_notify_until_variants_parse() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        c: "00002A25-0000-1000-8000-00805F9B34FB"
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.captures, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 3 } }
          steps:
            - bleNotify:
                gatt: c
                until: any
                timeoutMs: 5000
            - bleNotify:
                gatt: c
                until: { equals: "0x8001", encoding: bytes-raw }
                timeoutMs: 5000
            - bleNotify:
                gatt: c
                until: { matches: "^OK" }
                timeoutMs: 5000
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("parses");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    let untils: Vec<&BleNotifyUntil> = steps
        .iter()
        .filter_map(|s| match s {
            Step::BleNotify(n) => Some(&n.until),
            _ => None,
        })
        .collect();
    assert!(matches!(untils[0], BleNotifyUntil::Any));
    assert!(matches!(untils[1], BleNotifyUntil::Equals { .. }));
    assert!(matches!(untils[2], BleNotifyUntil::Matches { .. }));
}

// ---------------------------------------------------------------------------
// §11.8 bleSubscribe — CCCD-enable verb (success on descriptor-write ack)
// ---------------------------------------------------------------------------

#[test]
fn ble_subscribe_step_parses_with_gatt_resolution_and_opts() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        a: "00002A25-0000-1000-8000-00805F9B34FB"
        b: "00002A26-0000-1000-8000-00805F9B34FB"
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.subscribe, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 } }
          steps:
            - bleSubscribe:
                gatt: a
                timeoutMs: 1500
            - bleSubscribe:
                gatt: b
                timeoutMs: 1500
                tolerant: true
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("parses");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    let subs: Vec<_> = steps
        .iter()
        .filter_map(|s| match s {
            Step::BleSubscribe(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(subs.len(), 2);
    // gatt: names resolve to UUIDs at load time per §11.3.
    assert_eq!(subs[0].gatt, "00002A25-0000-1000-8000-00805F9B34FB");
    assert_eq!(subs[1].gatt, "00002A26-0000-1000-8000-00805F9B34FB");
    assert_eq!(subs[0].timeout_ms, 1500);
    assert!(!subs[0].opts.tolerant);
    assert!(subs[1].opts.tolerant);
}

// ---------------------------------------------------------------------------
// §3.2 signature scope (recognize-seed facts)
// ---------------------------------------------------------------------------

#[test]
fn signature_scope_carries_literal_facts() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let Signature::BleAdvert(legacy) = &gfx
        .signatures
        .iter()
        .find(|(name, _)| name == "bleLegacyAdvert")
        .unwrap()
        .1
    else {
        panic!("expected BLE signature");
    };
    assert_eq!(
        legacy.scope.get("style").map(String::as_str),
        Some("legacy")
    );
    assert!(matches!(legacy.suggests.confidence, Confidence::High));
    assert_eq!(legacy.suggests.connection, "ble");

    let Signature::BleAdvert(red) = &gfx
        .signatures
        .iter()
        .find(|(name, _)| name == "bleRedAdvert")
        .unwrap()
        .1
    else {
        panic!("expected BLE signature");
    };
    assert_eq!(red.scope.get("style").map(String::as_str), Some("red"));
    // RED captures 5 ASCII bytes into pairingKeyBytes AND shortSerial,
    // both from the manufacturer-data payload.
    assert_eq!(red.capture.len(), 2);
    let names: Vec<&str> = red.capture.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"pairingKeyBytes"));
    assert!(names.contains(&"shortSerial"));
    assert!(red
        .capture
        .iter()
        .all(|c| c.source == AdvertByteSource::ManufacturerData));
}

// ---------------------------------------------------------------------------
// transform: schema addition (post-resolution byte transforms)
// ---------------------------------------------------------------------------

#[test]
fn red_echo_write_carries_app_identifier_bit_or_transform() {
    // F557D96B echo is `value | 0x20000000`. The schema models that as
    // `transform: { bitOr: 0x20000000 }` on the Captured StepValue.
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let ble = gfx.ble.as_ref().unwrap();
    for plan_name in ["ble-pair", "ble-reconnect"] {
        let steps = &ble.establishment(plan_name).unwrap().steps;
        let echo_write = steps
            .iter()
            .filter_map(|s| match s {
                Step::If(i) if i.condition.value == "red" => Some(i),
                _ => None,
            })
            .flat_map(|i| i.then.iter())
            .find_map(|s| match s {
                Step::BleWrite(w)
                    if matches!(&w.value, StepValue::Captured { captured, .. } if captured == "idNumber") =>
                {
                    Some(w)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("echo bleWrite in {plan_name}"));
        match &echo_write.value {
            StepValue::Captured {
                captured,
                transform,
            } => {
                assert_eq!(captured, "idNumber");
                assert_eq!(*transform, vec![Transform::BitOr(0x20000000)]);
            }
            other => panic!("expected Captured with transform, got {other:?}"),
        }
    }
}

#[test]
fn unknown_transform_primitive_is_a_load_error() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { c: "00002A25-0000-1000-8000-00805F9B34FB" }
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          steps:
            - bleWrite:
                gatt: c
                value: { captured: x, transform: { rotateLeft: 4 } }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("unknown transform 'rotateLeft'"), "got: {msg}");
}

#[test]
fn captured_without_transform_still_parses() {
    let idx = real_index();
    let gfx = idx.models.iter().find(|m| m.id == "gfx100ii").unwrap();
    let steps = &gfx
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-pair")
        .unwrap()
        .steps;
    // The legacy else-branch bleWrite of pairingKey has no transform.
    let write_pk = steps
        .iter()
        .filter_map(|s| match s {
            Step::If(i) => Some(i),
            _ => None,
        })
        .flat_map(|i| i.else_branch.iter())
        .find_map(|s| match s {
            Step::BleWrite(w)
                if matches!(&w.value, StepValue::Captured { captured, .. } if captured == "pairingKeyBytes") =>
            {
                Some(w)
            }
            _ => None,
        })
        .expect("pairingKey write");
    match &write_pk.value {
        StepValue::Captured { transform, .. } => {
            assert!(
                transform.is_empty(),
                "no transform on legacy pairing-key write"
            );
        }
        other => panic!("expected Captured, got {other:?}"),
    }
}

#[test]
fn transform_chain_list_form_parses_in_order() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { c: "00002A25-0000-1000-8000-00805F9B34FB" }
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.transform, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 } }
          steps:
            - bleRead:
                gatt: c
                encoding: u8
                captureAs: flags
                transform:
                  - slice: { at: 3, length: 1 }
                  - bits: { mask: 0x0C, shift: 2 }
            - bleWrite:
                gatt: c
                value:
                  captured: flags
                  transform:
                    - reverseBytes: {}
                    - dropPrefix: 2
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("chain forms load");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match &steps[0] {
        Step::BleRead(r) => assert_eq!(
            r.transform,
            vec![
                Transform::Slice {
                    at: 3,
                    length: Some(1)
                },
                Transform::Bits {
                    mask: 0x0C,
                    shift: 2
                },
            ]
        ),
        other => panic!("expected bleRead, got {other:?}"),
    }
    match &steps[1] {
        Step::BleWrite(w) => match &w.value {
            StepValue::Captured { transform, .. } => assert_eq!(
                *transform,
                vec![Transform::ReverseBytes, Transform::DropPrefix(2)]
            ),
            other => panic!("expected Captured, got {other:?}"),
        },
        other => panic!("expected bleWrite, got {other:?}"),
    }
}

#[test]
fn statically_invalid_transform_operands_are_load_errors() {
    let template = |transform: &str| {
        format!(
            r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{ c: "00002A25-0000-1000-8000-00805F9B34FB" }}
      advert: {{ manufacturerCompanyId: 1 }}
      establishments:
        test:
          mechanism: test
          steps:
            - bleWrite:
                gatt: c
                value: {{ captured: x, transform: {transform} }}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#
        )
    };
    for (transform, needle) in [
        ("{ slice: { at: 0, length: 0 } }", "length 0"),
        ("{ bits: { mask: 0, shift: 1 } }", "mask 0"),
        ("{ reverseBytes: 7 }", "takes no operand"),
        (
            "{ padRight: { length: 65536, byte: 0 } }",
            "padRight.length must be <= 65535",
        ),
    ] {
        let err = ResolvedManufacturerIndex::from_yaml(&template(transform)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(needle), "for {transform}: got {msg}");
    }
}

// ---------------------------------------------------------------------------
// §11.8 CCCD mode + bleNotify field captures (multivendor pass)
// ---------------------------------------------------------------------------

#[test]
fn cccd_mode_and_notify_captures_parse_with_defaults() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { c: "00002A25-0000-1000-8000-00805F9B34FB" }
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.captures, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 3 } }
          steps:
            - bleSubscribe: { gatt: c, timeoutMs: 3000 }
            - bleSubscribe: { gatt: c, timeoutMs: 3000, mode: indicate }
            - bleNotify:
                gatt: c
                until: any
                mode: indicate
                captureAs: wholePayload
                capture:
                  - { at: 2, length: 1, encoding: u8, name: wifiStatus }
                  - at: 3
                    transform: { dropPrefix: 1 }
                    encoding: ascii
                    name: ssid
                timeoutMs: 5000
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("mode + captures load");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match (&steps[0], &steps[1]) {
        (Step::BleSubscribe(default_sub), Step::BleSubscribe(indicate_sub)) => {
            assert_eq!(
                default_sub.mode,
                CccdMode::Notify,
                "mode defaults to notify"
            );
            assert_eq!(indicate_sub.mode, CccdMode::Indicate);
        }
        other => panic!("expected two bleSubscribe steps, got {other:?}"),
    }
    match &steps[2] {
        Step::BleNotify(n) => {
            assert_eq!(n.mode, CccdMode::Indicate);
            assert_eq!(n.capture_as.as_deref(), Some("wholePayload"));
            assert_eq!(n.capture.len(), 2);
            assert_eq!(n.capture[0].at, 2);
            assert_eq!(n.capture[0].length, Some(1));
            assert_eq!(n.capture[0].encoding, Encoding::U8);
            assert_eq!(n.capture[0].name, "wifiStatus");
            assert_eq!(n.capture[1].at, 3);
            assert_eq!(n.capture[1].length, None, "omitted length = to end");
            assert_eq!(n.capture[1].transform, vec![Transform::DropPrefix(1)]);
        }
        other => panic!("expected bleNotify, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// bleRequestMtu + bleDiscoverServices setup verbs (multivendor pass)
// ---------------------------------------------------------------------------

#[test]
fn mtu_and_discover_services_verbs_parse() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { c: "00002A25-0000-1000-8000-00805F9B34FB" }
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.setup, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 4 } }
          steps:
            - bleConnect: {}
            - bleRequestMtu: { requestedMtu: 158, minimumMtu: 120 }
            - bleDiscoverServices: { tolerant: true, retries: 3, retryDelayMs: 250 }
            - bleRead: { gatt: c, encoding: bytes, captureAs: x }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("setup verbs load");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match &steps[1] {
        Step::BleRequestMtu(s) => {
            assert_eq!(s.requested_mtu, 158);
            assert_eq!(s.minimum_mtu, Some(120));
            assert!(!s.opts.tolerant);
        }
        other => panic!("expected bleRequestMtu, got {other:?}"),
    }
    assert!(matches!(&steps[2], Step::BleDiscoverServices(_)));
    match &steps[2] {
        Step::BleDiscoverServices(s) => {
            assert!(s.opts.tolerant);
            assert_eq!(s.opts.retries, 3);
            assert_eq!(s.opts.retry_delay_ms, 250);
        }
        other => panic!("expected bleDiscoverServices, got {other:?}"),
    }
    assert_eq!(steps[1].verb_name(), "bleRequestMtu");
    assert_eq!(steps[2].verb_name(), "bleDiscoverServices");
}

// `bleRequestMtu` floor validation (#400): a minimumMtu above the request
// target is contradictory, and the pre-split `mtu` field no longer parses.
#[test]
fn mtu_floor_above_request_target_is_rejected() {
    let template = |mtu_fields: &str| {
        format!(
            r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{}}
      advert: {{ manufacturerCompanyId: 1 }}
      establishments:
        test:
          mechanism: test
          steps:
            - bleConnect: {{}}
            - bleRequestMtu: {{ {mtu_fields} }}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#
        )
    };

    let err = ResolvedManufacturerIndex::from_yaml(&template("requestedMtu: 158, minimumMtu: 200"))
        .unwrap_err();
    assert!(
        err.to_string().contains("exceeds requestedMtu"),
        "got: {err}"
    );

    let err = ResolvedManufacturerIndex::from_yaml(&template("mtu: 158")).unwrap_err();
    assert!(
        err.to_string().contains("requestedMtu"),
        "the legacy field fails as a missing requestedMtu, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// blePeripheralName platform-name capture (#403)
// ---------------------------------------------------------------------------

#[test]
fn peripheral_name_verb_parses() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.setup, version: 1, displayRole: preparingConnection, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 } }
          steps:
            - bleConnect: {}
            - blePeripheralName: { captureAs: cameraName, tolerant: true }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("peripheral-name verb loads");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match &steps[1] {
        Step::BlePeripheralName(s) => {
            assert_eq!(s.capture_as, "cameraName");
            assert!(s.opts.tolerant);
        }
        other => panic!("expected blePeripheralName, got {other:?}"),
    }
    assert_eq!(steps[1].verb_name(), "blePeripheralName");
}

// ---------------------------------------------------------------------------
// §11.14 advert predicate model (multivendor pass)
// ---------------------------------------------------------------------------

fn predicate_fixture(require_block: &str) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{}}
      advert: {{ manufacturerCompanyId: 0x012D }}
      establishments: {{ test: {{ mechanism: test, steps: [] }} }}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
    signatures:
      s1:
        kind: bleAdvert
        require:
{require_block}
        suggests: {{ connection: ble, confidence: low }}
"#
    )
}

#[test]
fn nikon_style_signature_without_company_id_parses() {
    // The Nikon shape from the risk pass: recognition by LSS service UUID +
    // local-name prefix, no manufacturer data at all.
    let yaml = predicate_fixture(
        r#"          all:
            - serviceUuids: { contains: "0000DE00-3DD4-4255-8D62-6DC7B9BD5561" }
            - localName: { prefix: "Z " }
            - not: { txPower: { min: 0 } }"#,
    );
    let idx = ResolvedManufacturerIndex::from_yaml(&yaml).expect("nikon-style shape loads");
    let Signature::BleAdvert(sig) = &idx.models[0].signatures[0].1 else {
        panic!("expected BLE signature");
    };
    let AdvertPredicate::All(children) = &sig.require else {
        panic!("expected all-of");
    };
    assert_eq!(children.len(), 3);
    assert!(matches!(&children[2], AdvertPredicate::Not(_)));
}

#[test]
fn manufacturer_payload_constraint_without_company_id_matches() {
    let yaml = predicate_fixture(
        r#"          manufacturerData:
            minLength: 2
            assertByte: { index: 0, equals: 0x42 }"#,
    );
    let idx = ResolvedManufacturerIndex::from_yaml(&yaml)
        .expect("manufacturerData without companyId but with payload constraint loads");
    let Signature::BleAdvert(sig) = &idx.models[0].signatures[0].1 else {
        panic!("expected BLE signature");
    };
    let facts = BleAdvertFacts {
        manufacturer_data: Some((0x9999, vec![0x42, 0x10])),
        ..Default::default()
    };
    assert!(
        advert_matches(sig, &facts),
        "payload constraint should match regardless of company id when omitted"
    );
    let wrong = BleAdvertFacts {
        manufacturer_data: Some((0x9999, vec![0x41, 0x10])),
        ..Default::default()
    };
    assert!(!advert_matches(sig, &wrong));
}

#[test]
fn service_data_and_raw_ad_record_predicates_evaluate() {
    let yaml = predicate_fixture(
        r#"          all:
            - serviceData:
                uuid: "FE2C"
                minLength: 4
                assertByte: { index: 0, equals: 0xaa }
            - rawAdRecord:
                adType: 0xff
                minLength: 4
                assertByte:
                  - { index: 0, equals: 0x2d }
                  - { index: 1, equals: 0x01 }"#,
    );
    let idx = ResolvedManufacturerIndex::from_yaml(&yaml)
        .expect("serviceData/rawAdRecord predicate loads");
    let Signature::BleAdvert(sig) = &idx.models[0].signatures[0].1 else {
        panic!("expected BLE signature");
    };
    let facts = BleAdvertFacts {
        service_data: vec![("fe2c".into(), vec![0xaa, 0xbb, 0xcc, 0xdd])],
        // Raw AD manufacturer payload as seen on air: company id included.
        ad_records: vec![(0xff, vec![0x2d, 0x01, 0x03, 0x00])],
        ..Default::default()
    };
    assert!(advert_matches(sig, &facts));
    let missing_raw = BleAdvertFacts {
        service_data: vec![("fe2c".into(), vec![0xaa, 0xbb, 0xcc, 0xdd])],
        ..Default::default()
    };
    assert!(!advert_matches(sig, &missing_raw));
}

#[test]
fn statically_invalid_predicates_are_load_errors() {
    for (require, needle) in [
        ("          all: []", "empty predicate list"),
        (
            "          localName: { prefix: \"A\", equals: \"B\" }",
            "exactly one of",
        ),
        ("          txPower: {}", "at least one of min/max"),
        ("          manufacturerData: {}", "vacuous"),
        (
            "          manufacturerData: { length: 6, minLength: 5 }",
            "mutually exclusive",
        ),
        (
            "          manufacturerData: { assertBits: { offset: 0, mask: 0, equals: 0 } }",
            "mask 0",
        ),
        (
            "          windSpeed: { knots: 12 }",
            "unknown advert predicate",
        ),
    ] {
        let err = ResolvedManufacturerIndex::from_yaml(&predicate_fixture(require)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(needle), "for `{require}`: got {msg}");
    }
}

#[test]
fn invalid_cccd_modes_are_load_errors() {
    let template = |verb: &str| {
        format!(
            r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{ c: "00002A25-0000-1000-8000-00805F9B34FB" }}
      advert: {{ manufacturerCompanyId: 1 }}
      establishments:
        test:
          mechanism: test
          steps:
            - {verb}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#
        )
    };
    for step in [
        "bleSubscribe: { gatt: c, timeoutMs: 3000, mode: confirm }",
        "bleNotify: { gatt: c, until: any, timeoutMs: 3000, mode: confirm }",
    ] {
        let err = ResolvedManufacturerIndex::from_yaml(&template(step)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("confirm") || msg.contains("unknown variant"),
            "for `{step}`: got {msg}"
        );
    }
}

#[test]
fn capture_sources_parse_in_both_authoring_forms() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {}
      advert: { manufacturerCompanyId: 0x012D }
      establishments: { test: { mechanism: test, steps: [] } }
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
    signatures:
      s1:
        kind: bleAdvert
        require:
          manufacturerData: { companyId: "{ble.advert.manufacturerCompanyId}" }
        capture:
          - { source: manufacturerData, at: 1, length: 2, encoding: u16-le, name: model }
          - { source: localName, encoding: utf8, name: name }
          - { source: { rawAdRecord: 0x21 }, at: 1, encoding: bytes, name: raw21 }
          - source: { serviceData: "FE2C" }
            transform: { dropPrefix: 3 }
            encoding: ascii
            name: ssid
        suggests: { connection: ble, confidence: low }
"#;
    let idx = ResolvedManufacturerIndex::from_yaml(yaml).expect("capture sources load");
    let Signature::BleAdvert(sig) = &idx.models[0].signatures[0].1 else {
        panic!("expected BLE signature");
    };
    assert_eq!(sig.capture.len(), 4);
    assert_eq!(sig.capture[0].source, AdvertByteSource::ManufacturerData);
    assert_eq!(sig.capture[1].source, AdvertByteSource::LocalName);
    assert_eq!(
        sig.capture[2].source,
        AdvertByteSource::RawAdRecord { ad_type: 0x21 }
    );
    assert_eq!(
        sig.capture[3].source,
        AdvertByteSource::ServiceData {
            uuid: "FE2C".into()
        }
    );
    assert_eq!(sig.capture[3].transform, vec![Transform::DropPrefix(3)]);
}

// ---------------------------------------------------------------------------
// §11.15 bleAwaitUntil — deserialize, validate, gatt-resolution
// ---------------------------------------------------------------------------

#[test]
fn fuji_condition_retry_parses_with_resolved_diagnostic_gatt() {
    let index = real_index();
    let plan = index.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("ble-establish-wifi-ap")
        .unwrap();
    let retry = plan
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Retry(retry) => Some(retry),
            _ => None,
        })
        .expect("launch retry parses");
    assert_eq!(retry.max_attempts, 2);
    assert_eq!(retry.retry_delay_ms, 5000);
    assert!(retry.on_failure.is_empty());
    assert!(matches!(
        &plan.steps[2],
        Step::BleAwaitUntil(await_step)
            if matches!(await_step.source, camera_config::index::AwaitSource::Read { .. })
                && await_step.fail_when.is_none()
                && await_step.until.field == "apStateBaseline"
                && await_step.capture.iter().any(|capture| capture.name == "apStateBaseline")
    ));
    assert!(matches!(&plan.steps[3], Step::BleSubscribe(_)));
    assert!(matches!(
        &retry.steps[1],
        Step::BleAwaitUntil(await_step)
            if matches!(
                await_step.source,
                camera_config::index::AwaitSource::Notify { seed_read: false, .. }
            ) && await_step
                .fail_when
                .as_ref()
                .is_some_and(|p| p.field == "apStateRaw" && p.value == "0080")
                && await_step
                .failure_evidence
                .as_ref()
                .is_some_and(|evidence| evidence.when.field == "stateErrorDetails"
                    && evidence.when.op == camera_config::index::PredicateOp::Ne
                    && evidence.when.value == "0")
                && await_step.until.field == "apStateRaw"
                && await_step.until.value == "0180"
    ));
    assert!(matches!(
        &retry.steps[0],
        Step::BleWrite(write)
            if write.notification_fence.as_deref()
                == Some("A68E3F66-0FCC-4395-8D4C-AA980B5877FA")
    ));
    let Step::BleAwaitUntil(await_step) = &retry.steps[1] else {
        unreachable!()
    };
    let evidence = await_step
        .failure_evidence
        .as_ref()
        .expect("NotLaunched probes fresh error details");
    assert!(matches!(
        &evidence.steps[..],
        [Step::BleRead(read)]
            if read.gatt == "1587B102-0B6D-4B63-9226-66FCC6D17387"
                && read.capture_as == "stateErrorDetails"
    ));

    // Step's serializer is intentionally not the authored one-entry mapping,
    // so isolate the retry record fields from its nested step payloads here.
    let mut retry_shape = retry.clone();
    retry_shape.steps.clear();
    retry_shape.on_failure.clear();
    let yaml = serde_yaml::to_string(&retry_shape).expect("retry serializes");
    assert_eq!(
        yaml.lines()
            .filter(|line| line.starts_with("retryDelayMs:"))
            .count(),
        1,
        "retry policy has one unambiguous delay field: {yaml}",
    );
}

#[test]
fn notification_fence_requires_a_declared_gatt_characteristic() {
    let yaml = data("fuji/index.yaml").replacen(
        "notificationFence: apState",
        "notificationFence: missingFenceCharacteristic",
        1,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error.to_string().contains("notificationFence")
            && error.to_string().contains("missingFenceCharacteristic"),
        "got: {error}"
    );
}

#[test]
fn retry_validation_rejects_zero_max_attempts() {
    let yaml = data("fuji/index.yaml").replacen("maxAttempts: 2", "maxAttempts: 0", 1);
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error.to_string().contains("maxAttempts must be > 0"),
        "got: {error}",
    );
}

#[test]
fn rejection_reason_requires_a_terminal_condition() {
    let yaml = await_fixture(
        r#"                source: { read: statusChar }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                rejectionReason: reserved_image_transfer
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rejectionReason requires failWhen"),
        "got: {error}"
    );
}

#[test]
fn rejection_reason_is_a_lowercase_identifier() {
    for (reason, valid) in [
        ("reserve2_active", true),
        ("3_state", false),
        ("404", false),
        ("Reserved", false),
        ("a__b", false),
        ("_a", false),
    ] {
        let yaml = await_fixture(&format!(
            r#"                source: {{ read: statusChar }}
                capture: {{ at: 0, length: 1, encoding: u8, name: status }}
                until: {{ status: {{ eq: 1 }} }}
                failWhen: {{ status: {{ eq: 3 }} }}
                rejectionReason: "{reason}"
                timeoutMs: 5000"#,
        ));
        let index = ResolvedManufacturerIndex::from_yaml(&yaml);
        if valid {
            index.unwrap();
        } else {
            let error = index.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("must be a lowercase snake-case identifier"),
                "got: {error}"
            );
        }
    }
}

#[test]
fn rejection_reason_cannot_be_exported_from_runtime_scope() {
    let yaml = data("fuji/index.yaml").replacen(
        "failureContext: [apState, stateErrorDetails]",
        "failureContext: [apState, rejectionReason]",
        1,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error.to_string().contains("rejectionReason is reserved"),
        "got: {error}"
    );
}

#[test]
fn seeded_notify_rejects_fail_when_at_validation() {
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar, seedRead: true } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failWhen: { status: { eq: 0 } }
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("notify seedRead cannot be combined with failWhen"),
        "got: {error}",
    );
}

#[test]
fn failure_evidence_requires_fail_when() {
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failureEvidence:
                  steps:
                    - bleRead: { gatt: statusChar, encoding: u8, captureAs: detail }
                  when: { detail: { ne: 0 } }
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failureEvidence requires failWhen"),
        "got: {error}",
    );
}

#[test]
fn failure_evidence_requires_probe_steps() {
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failWhen: { status: { eq: 0 } }
                failureEvidence:
                  steps: []
                  when: { detail: { ne: 0 } }
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failureEvidence steps must not be empty"),
        "got: {error}",
    );
}

#[test]
fn failure_evidence_rejects_mixed_case_uuid_for_notify_source() {
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failWhen: { status: { eq: 0 } }
                failureEvidence:
                  steps:
                    - bleRead: { gatt: 0000cc09-0000-1000-8000-00805f9b34fb, encoding: u8, captureAs: detail }
                  when: { detail: { ne: 0 } }
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failureEvidence cannot read its notify source characteristic"),
        "got: {error}",
    );
}

#[test]
fn failure_evidence_rejects_nested_read_of_notify_source() {
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failWhen: { status: { eq: 0 } }
                failureEvidence:
                  steps:
                    - if:
                        condition: { status: { eq: 0 } }
                        then:
                          - bleRead: { gatt: statusChar, encoding: u8, captureAs: detail }
                  when: { detail: { ne: 0 } }
                timeoutMs: 5000"#,
    );
    let error = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failureEvidence cannot read its notify source characteristic"),
        "got: {error}",
    );
}

#[test]
fn seeded_notify_rejection_is_validated_inside_ble_actions() {
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        statusChar: "0000CC09-0000-1000-8000-00805F9B34FB"
      advert: { manufacturerCompanyId: 1 }
      actions:
        test-action:
          steps:
            - bleAwaitUntil:
                source: { notify: { gatt: statusChar, seedRead: true } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                failWhen: { status: { eq: 0 } }
                timeoutMs: 5000
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let error = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    assert!(
        error.to_string().contains("actions.test-action.steps[0]")
            && error
                .to_string()
                .contains("notify seedRead cannot be combined with failWhen"),
        "got: {error}",
    );
}

fn await_fixture(step_body: &str) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        statusChar: "0000CC09-0000-1000-8000-00805F9B34FB"
        requestChar: "0000CC08-0000-1000-8000-00805F9B34FB"
      advert: {{ manufacturerCompanyId: 1 }}
      establishments:
        test:
          mechanism: test
          activities:
            - {{ id: camera.test.await, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: {{ sequence: steps, startStep: 0, endStepExclusive: 2 }} }}
          steps:
            - bleConnect: {{}}
            - bleAwaitUntil:
{step_body}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#
    )
}

#[test]
fn ble_await_until_both_source_forms_parse_and_resolve_gatt() {
    // notify-source with onEach; gatt names in source + onEach resolve to UUIDs.
    let yaml = await_fixture(
        r#"                source: { notify: { gatt: statusChar, mode: indicate, seedRead: true } }
                capture: { at: 0, length: 1, encoding: u8, name: status }
                until: { status: { eq: 1 } }
                onEach:
                  - bleWrite: { gatt: requestChar, value: { literal: "01" } }
                timeoutMs: 5000
                intervalMs: 250"#,
    );
    let idx = ResolvedManufacturerIndex::from_yaml(&yaml).expect("notify form loads");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match &steps[1] {
        Step::BleAwaitUntil(s) => {
            match &s.source {
                camera_config::index::AwaitSource::Notify {
                    gatt,
                    mode,
                    seed_read,
                } => {
                    assert_eq!(
                        gatt, "0000CC09-0000-1000-8000-00805F9B34FB",
                        "source gatt resolved"
                    );
                    assert_eq!(*mode, CccdMode::Indicate);
                    assert!(*seed_read);
                }
                other => panic!("expected notify source, got {other:?}"),
            }
            assert_eq!(s.until.field, "status");
            assert_eq!(s.timeout_ms, 5000);
            assert_eq!(s.interval_ms, 250);
            // onEach's gatt resolved too.
            match &s.on_each[0] {
                Step::BleWrite(w) => {
                    assert_eq!(w.gatt, "0000CC08-0000-1000-8000-00805F9B34FB")
                }
                other => panic!("expected bleWrite in onEach, got {other:?}"),
            }
        }
        other => panic!("expected bleAwaitUntil, got {other:?}"),
    }

    // read-source (bare-string gatt), no onEach.
    let yaml = await_fixture(
        r#"                source: { read: statusChar }
                capture: { at: 0, length: 1, encoding: u8, name: color }
                until: { color: { eq: 1 } }
                timeoutMs: 3000"#,
    );
    let idx = ResolvedManufacturerIndex::from_yaml(&yaml).expect("read form loads");
    let steps = &idx.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .steps;
    match &steps[1] {
        Step::BleAwaitUntil(s) => match &s.source {
            camera_config::index::AwaitSource::Read { gatt } => {
                assert_eq!(
                    gatt, "0000CC09-0000-1000-8000-00805F9B34FB",
                    "read gatt resolved"
                );
                assert!(s.on_each.is_empty());
            }
            other => panic!("expected read source, got {other:?}"),
        },
        other => panic!("expected bleAwaitUntil, got {other:?}"),
    }
}

#[test]
fn ble_await_until_notify_seed_read_defaults_and_round_trips() {
    let ordinary: AwaitSource =
        serde_yaml::from_str("notify: { gatt: statusChar }").expect("ordinary notify parses");
    assert!(matches!(
        ordinary,
        AwaitSource::Notify {
            seed_read: false,
            ..
        }
    ));
    let ordinary_yaml = serde_yaml::to_string(&ordinary).expect("ordinary notify serializes");
    assert!(
        !ordinary_yaml.contains("seedRead"),
        "false stays omitted: {ordinary_yaml}"
    );

    let seeded: AwaitSource =
        serde_yaml::from_str("notify: { gatt: statusChar, mode: indicate, seedRead: true }")
            .expect("seeded notify parses");
    let seeded_yaml = serde_yaml::to_string(&seeded).expect("seeded notify serializes");
    assert!(seeded_yaml.contains("seedRead: true"), "got: {seeded_yaml}");
    assert_eq!(
        serde_yaml::from_str::<AwaitSource>(&seeded_yaml).expect("seeded notify reparses"),
        seeded
    );
}

#[test]
fn ble_await_until_validation_rejects_bad_forms() {
    // timeoutMs: 0 — an await needs a budget.
    let yaml = await_fixture(
        r#"                source: { read: statusChar }
                until: { x: { eq: 1 } }
                timeoutMs: 0"#,
    );
    let err = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        err.to_string().contains("timeoutMs must be > 0"),
        "got: {err}"
    );

    // unknown source key.
    let yaml = await_fixture(
        r#"                source: { poll: statusChar }
                until: { x: { eq: 1 } }
                timeoutMs: 1000"#,
    );
    let err = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        err.to_string().contains("unknown awaitSource 'poll'"),
        "got: {err}"
    );

    // undefined gatt symbolic name in the source.
    let yaml = await_fixture(
        r#"                source: { read: notDeclared }
                until: { x: { eq: 1 } }
                timeoutMs: 1000"#,
    );
    let err = ResolvedManufacturerIndex::from_yaml(&yaml).unwrap_err();
    assert!(
        err.to_string()
            .contains("undefined gatt symbolic name 'notDeclared'"),
        "got: {err}"
    );
}

#[test]
fn post_exit_readiness_rejects_acquire_firmware() {
    // The gate is a fixed sequence: §11.5 firmware tiering applies to `steps`
    // only, and executors walk the gate without a refinement context — reject
    // at parse time rather than silently skipping refinement at run time.
    // Nested inside `if.then` to prove the guard recurses into branches.
    let yaml = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt:
        statusChar: "0000CC09-0000-1000-8000-00805F9B34FB"
      advert: { manufacturerCompanyId: 1 }
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.gate, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 0, endStepExclusive: 1 } }
            - { id: camera.test.connect, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }
          postExitReadiness:
            - if:
                condition: { style: { eq: legacy } }
                then:
                  - acquireFirmware:
                      from: { bleAdvert: { offset: 0, length: 1, encoding: u8 } }
          steps:
            - bleConnect: {}
models:
  - id: tm1
    displayName: "Test"
    inherits: [test]
    manifest: tm1.yaml
"#;
    let err = ResolvedManufacturerIndex::from_yaml(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("acquireFirmware is not allowed in postExitReadiness"),
        "got: {msg}"
    );
    assert!(
        msg.contains("postExitReadiness[0].then[0]"),
        "path names the nested step: {msg}"
    );
}

fn activity_index(activities: &str, steps: &str) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{}}
      advert: {{}}
      establishments:
        test:
          mechanism: test
          activities:
{activities}
          steps:
{steps}
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#
    )
}

#[test]
fn connection_activity_spans_reject_invalid_coverage_and_metadata() {
    let cases = [
        (
            "requires 1",
            "            - { id: camera.test.first, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.second, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 2, endStepExclusive: 3 } }",
        ),
        (
            "requires 2",
            "            - { id: camera.test.first, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 } }\n            - { id: camera.test.second, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 1, endStepExclusive: 3 } }",
        ),
        (
            "outside sequence length",
            "            - { id: camera.test.first, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 4 } }",
        ),
        (
            "duplicate activity id",
            "            - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 1, endStepExclusive: 3 } }",
        ),
        (
            "version",
            "            - { id: camera.test.zero, version: 0, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 3 } }",
        ),
        (
            "defaultExpectedDurationMs",
            "            - { id: camera.test.zero, version: 1, displayRole: connecting, defaultExpectedDurationMs: 0, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 3 } }",
        ),
        (
            "must use executorSpan",
            "            - { id: camera.test.host, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: host } }",
        ),
    ];
    let steps =
        "            - bleConnect: {}\n            - bleConnect: {}\n            - bleConnect: {}";
    for (needle, activities) in cases {
        let error = ResolvedManufacturerIndex::from_yaml(&activity_index(activities, steps))
            .expect_err(needle);
        assert!(error.to_string().contains(needle), "{needle}: {error}");
    }
}

#[test]
fn connection_activity_span_covers_nested_steps_and_unknown_roles() {
    let activities = "            - { id: camera.test.future, version: 1, displayRole: futureRole, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    let steps = "            - if:\n                condition: { style: { eq: red } }\n                then:\n                  - bleConnect: {}\n                  - retry:\n                      steps: [{ bleConnect: {} }]\n                      whenFailure: other\n                      retryWhen: { style: { eq: red } }\n                      maxAttempts: 1";
    let index = ResolvedManufacturerIndex::from_yaml(&activity_index(activities, steps))
        .expect("a top-level span covers every nested child");
    assert!(matches!(
        index.models[0].ble.as_ref().unwrap().establishments["test"].activities[0]
            .display_role,
        camera_config::ConnectionActivityDisplayRole::Unknown(ref raw) if raw == "futureRole"
    ));
    assert!(
        !index.models[0].ble.as_ref().unwrap().establishments["test"].activities[0].optional,
        "optional defaults to false when the key is absent"
    );

    ResolvedManufacturerIndex::from_yaml(&activity_index("            []", "            []"))
        .expect("an empty preliminary plan needs no activities");
}

fn activity_order_index(activities: &str) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{}}
      advert: {{}}
      establishments:
        test:
          mechanism: test
          activities:
{activities}
          postExitReadiness:
            - bleConnect: {{}}
            - bleConnect: {{}}
          steps:
            - bleConnect: {{}}
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#
    )
}

#[test]
fn establishment_activities_follow_cross_sequence_chronology() {
    let steps_first = "            - { id: camera.test.connect, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.readiness, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 0, endStepExclusive: 2 } }";
    let error = ResolvedManufacturerIndex::from_yaml(&activity_order_index(steps_first))
        .expect_err("steps spans cannot precede post-exit readiness spans");
    assert!(error
        .to_string()
        .contains("postExitReadiness activity spans must precede steps activity spans"));

    let interleaved = "            - { id: camera.test.readiness-first, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.connect, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.readiness-second, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 1, endStepExclusive: 2 } }";
    let error = ResolvedManufacturerIndex::from_yaml(&activity_order_index(interleaved))
        .expect_err("activity sequences cannot interleave");
    assert!(error
        .to_string()
        .contains("postExitReadiness activity spans must precede steps activity spans"));

    let post_exit_first = "            - { id: camera.test.readiness-first, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 0, endStepExclusive: 1 } }\n            - { id: camera.test.readiness-second, version: 1, displayRole: waitingForCamera, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: postExitReadiness, startStep: 1, endStepExclusive: 2 } }\n            - { id: camera.test.connect, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    ResolvedManufacturerIndex::from_yaml(&activity_order_index(post_exit_first))
        .expect("post-exit readiness spans followed by steps spans are chronological");
}

#[test]
fn host_activity_checkpoints_are_unique_and_metadata_is_consistent() {
    let invalid_body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  ble:
    activities:
      - { id: camera.test.first, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: same } }
      - { id: camera.test.second, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: same } }
"#;
    let error = camera_config::CameraManifest::from_yaml(invalid_body)
        .expect_err("duplicate host checkpoints fail");
    assert!(error.to_string().contains("duplicates checkpoint"));

    let index = data("fuji/index.yaml").replacen(
        "defaultExpectedDurationMs: 4000",
        "defaultExpectedDurationMs: 4001",
        1,
    );
    let error = ConfigStore::from_manufacturer_index(&index, real_fuji_bodies())
        .expect_err("repeated id/version metadata must agree");
    assert!(error.to_string().contains("metadata differs"));
}

#[test]
fn typed_host_establishment_actions_validate_and_reach_the_loader() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  app:
    activities:
      - { id: camera.network.associate, version: 1, displayRole: joiningNetwork, defaultExpectedDurationMs: 1, interactionRequired: false, hostEstablishment: { networkIdentityExact: { expectedScope: ssid } } }
      - { id: camera.session.open, version: 1, displayRole: openingSession, defaultExpectedDurationMs: 1, interactionRequired: false, hostEstablishment: { retainedSessionOpen: { socketRole: command } } }
"#;
    let manifest = camera_config::CameraManifest::from_yaml(body)
        .expect("typed host actions are valid body-manifest activities");
    assert!(matches!(
        manifest.connections["app"].activities[0].binding,
        camera_config::ConnectionActivityBinding::HostEstablishment(
            camera_config::HostEstablishmentBinding {
                host_establishment:
                    camera_config::ConnectionActivityHostEstablishment::NetworkIdentityExact {
                        ref network_identity_exact,
                    },
            },
        ) if network_identity_exact.expected_scope == "ssid"
    ));
    assert!(matches!(
        manifest.connections["app"].activities[1].binding,
        camera_config::ConnectionActivityBinding::HostEstablishment(
            camera_config::HostEstablishmentBinding {
                host_establishment:
                    camera_config::ConnectionActivityHostEstablishment::RetainedSessionOpen {
                        ref retained_session_open,
                    },
            },
        ) if retained_session_open.socket_role == camera_config::SocketRole::Command
    ));

    let invalid = body.replace("expectedScope: ssid", "expectedScope: ''");
    let error = camera_config::CameraManifest::from_yaml(&invalid)
        .expect_err("an exact network gate needs a runtime scope key");
    assert!(error
        .to_string()
        .contains("expectedScope must not be empty"));

    for socket_role in ["event", "liveView"] {
        let invalid = body.replace("socketRole: command", &format!("socketRole: {socket_role}"));
        let error = camera_config::CameraManifest::from_yaml(&invalid)
            .expect_err("only the command socket can open and retain a PTP/IP session");
        assert!(
            error
                .to_string()
                .contains("retainedSessionOpen.socketRole must be command"),
            "socketRole {socket_role}: {error}"
        );
    }

    let both_actions = body.replace(
        "{ networkIdentityExact: { expectedScope: ssid } }",
        "{ networkIdentityExact: { expectedScope: ssid }, retainedSessionOpen: { socketRole: command } }",
    );
    camera_config::CameraManifest::from_yaml(&both_actions)
        .expect_err("a host establishment mapping must select exactly one action");

    let duplicate_network = body.replace(
        "{ retainedSessionOpen: { socketRole: command } }",
        "{ networkIdentityExact: { expectedScope: ssid } }",
    );
    let error = camera_config::CameraManifest::from_yaml(&duplicate_network)
        .expect_err("an exact network gate cannot repeat the same expected scope");
    assert!(error.to_string().contains("duplicates exact network gate"));

    let duplicate_session = body.replace(
        "{ networkIdentityExact: { expectedScope: ssid } }",
        "{ retainedSessionOpen: { socketRole: command } }",
    );
    let error = camera_config::CameraManifest::from_yaml(&duplicate_session)
        .expect_err("a retained-session gate cannot repeat the same socket role");
    assert!(error
        .to_string()
        .contains("duplicates retained session gate"));
}

#[test]
fn host_establishment_scope_must_be_produced_by_the_selected_plan() {
    let index = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { wifi: "00000000-0000-0000-0000-000000000001" }
      advert: {}
      establishments:
        test:
          mechanism: test
          activities:
            - { id: camera.test.produce-network, version: 1, displayRole: startingNetwork, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }
          steps:
            - if:
                condition: { style: { eq: red } }
                then:
                  - bleRead: { gatt: wifi, encoding: utf8, captureAs: nestedSsid }
                  - bleAwaitUntil:
                      source: { read: wifi }
                      captureAs: awaitState
                      until: { awaitState: { eq: ready } }
                      failWhen: { awaitState: { eq: failed } }
                      failureEvidence:
                        steps:
                          - bleRead: { gatt: wifi, encoding: utf8, captureAs: failureEvidenceOnly }
                        when: { failureEvidenceOnly: { eq: confirmed } }
                      timeoutMs: 100
                  - bleAwaitUntil:
                      source: { read: wifi }
                      capture: { at: 0, length: 1, encoding: u8, name: awaitState2 }
                      captureAs: awaitState2Raw
                      until: { awaitState2: { eq: "1" } }
                      timeoutMs: 100
                      onEach:
                        - bleRead: { gatt: wifi, encoding: utf8, captureAs: onEachSsid }
                  - retry:
                      steps:
                        - bleRead: { gatt: wifi, encoding: utf8, captureAs: retrySuccessSsid }
                      whenFailure: other
                      onFailure:
                        - bleRead: { gatt: wifi, encoding: utf8, captureAs: retryFailureOnly }
                      retryWhen: { style: { eq: red } }
                      maxAttempts: 1
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#;
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  app:
    establishment: test
    activities:
      - { id: camera.network.associate, version: 1, displayRole: joiningNetwork, defaultExpectedDurationMs: 1, interactionRequired: false, hostEstablishment: { networkIdentityExact: { expectedScope: nestedSsid } } }
"#;
    ConfigStore::from_manufacturer_index(
        index,
        BTreeMap::from([("tm1".to_string(), body.to_string())]),
    )
    .expect("a nested establishment step can produce the exact-network scope");

    for success_scope in ["onEachSsid", "retrySuccessSsid"] {
        let valid = body.replace(
            "expectedScope: nestedSsid",
            &format!("expectedScope: {success_scope}"),
        );
        ConfigStore::from_manufacturer_index(index, BTreeMap::from([("tm1".to_string(), valid)]))
            .unwrap_or_else(|e| {
                panic!("{success_scope} is a successful producer and must be accepted: {e}")
            });
    }

    let invalid = body.replace("expectedScope: nestedSsid", "expectedScope: nestedSsidTypo");
    let error =
        ConfigStore::from_manufacturer_index(index, BTreeMap::from([("tm1".to_string(), invalid)]))
            .expect_err("an unproduced exact-network scope must fail closed");
    assert!(error
        .to_string()
        .contains("is not persisted or produced by establishment 'test'"));

    for failure_only_scope in ["failureEvidenceOnly", "retryFailureOnly"] {
        let invalid = body.replace(
            "expectedScope: nestedSsid",
            &format!("expectedScope: {failure_only_scope}"),
        );
        let error = ConfigStore::from_manufacturer_index(
            index,
            BTreeMap::from([("tm1".to_string(), invalid)]),
        )
        .expect_err("failure-path-only captures cannot satisfy a success-path gate");
        assert!(
            error
                .to_string()
                .contains("is not persisted or produced by establishment 'test'"),
            "{failure_only_scope}: {error}"
        );
    }
}

#[test]
fn repeated_activity_version_includes_binding_identity() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  first:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: first } }
  second:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: second } }
"#;
    let error = camera_config::CameraManifest::from_yaml(body)
        .expect_err("body descriptors cannot change checkpoint identity without a version bump");
    assert!(error.to_string().contains("binding identity differs"));

    let activities = "            - { id: camera.test.shared, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  ble:
    activities:
      - { id: camera.test.shared, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: connected } }
"#;
    let error = ConfigStore::from_manufacturer_index(
        &activity_index(activities, "            - bleConnect: {}"),
        BTreeMap::from([("tm1".to_string(), body.to_string())]),
    )
    .expect_err("store descriptors cannot change binding identity without a version bump");
    assert!(error.to_string().contains("binding identity differs"));
}

#[test]
fn saved_camera_reconnect_requires_an_indexed_reconnect_route() {
    let index = r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: { state: "00000000-0000-0000-0000-000000000001" }
      advert: {}
      reconnect: { scanTimeoutMs: 1000 }
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#;
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  app:
    bindings: { command: 15740 }
cameraInitiatedTransfer:
  trigger:
    match: all
    states: [{ gatt: state, triggerValues: ["01"] }]
  handoff: { connection: app, socketRole: command }
  monitorRecovery: savedCameraReconnect
  receive:
    mode: receive
    count: { property: "0xd212", member: "0xdf41" }
    headIndex: 1
    metadata: { operation: "0x1008", phases: [afterCountBeforeModeEntry] }
    data: { operation: "0x101b", chunkLimitProperty: "0xd235" }
    completion: readToEof
"#;
    let error = ConfigStore::from_manufacturer_index(
        index,
        BTreeMap::from([("tm1".to_string(), body.to_string())]),
    )
    .expect_err("monitor recovery cannot name a reconnect policy without a decision route");
    assert!(error
        .to_string()
        .contains("requires at least one BLE reconnect route"));
}

#[test]
fn activity_optional_participates_in_metadata_identity() {
    let mut index = data("fuji/index.yaml");
    let repeated_connect = "              interactionRequired: false\n              executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 }";
    let second = index
        .rfind(repeated_connect)
        .expect("the repeated camera.link.connect descriptor exists");
    let insert_at = second + "              interactionRequired: false\n".len();
    index.insert_str(insert_at, "              optional: true\n");
    let error = ResolvedManufacturerIndex::from_yaml(&index)
        .expect_err("index descriptors with different optional metadata must fail");
    assert!(error.to_string().contains("metadata differs"));

    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  first:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: first } }
  second:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, optional: true, hostCheckpoint: { name: second } }
"#;
    let error = camera_config::CameraManifest::from_yaml(body)
        .expect_err("body descriptors with different optional metadata must fail");
    assert!(error.to_string().contains("metadata differs"));

    let activities = "            - { id: camera.test.shared, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, optional: true, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  ble:
    establishment: test
    activities:
      - { id: camera.test.shared, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: connected } }
"#;
    let error = ConfigStore::from_manufacturer_index(
        &activity_index(activities, "            - bleConnect: {}"),
        BTreeMap::from([("tm1".to_string(), body.to_string())]),
    )
    .expect_err("cross-layer descriptors with different optional metadata must fail");
    assert!(error.to_string().contains("metadata differs"));
}

#[test]
fn activity_title_participates_in_metadata_identity() {
    let mut index = data("fuji/index.yaml");
    let repeated_title = "title: Connecting over Bluetooth";
    let second = index
        .rfind(repeated_title)
        .expect("the repeated camera.link.connect title exists");
    index.replace_range(second..second + repeated_title.len(), "title: Reconnecting");
    let error = ResolvedManufacturerIndex::from_yaml(&index)
        .expect_err("index descriptors with different titles must fail");
    assert!(error.to_string().contains("metadata differs"));

    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  first:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, title: First title, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: first } }
  second:
    activities:
      - { id: camera.test.same, version: 1, displayRole: connecting, title: Second title, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: first } }
"#;
    let error = camera_config::CameraManifest::from_yaml(body)
        .expect_err("body descriptors with different titles must fail");
    assert!(error.to_string().contains("metadata differs"));

    let mut bodies = real_fuji_bodies();
    let xa7 = bodies["xa7"].replacen(
        "title: Tap Join to connect to the camera",
        "title: Different title",
        1,
    );
    assert_ne!(
        xa7, bodies["xa7"],
        "fixture replacement must find the title"
    );
    bodies.insert("xa7".to_string(), xa7);
    let error = ConfigStore::from_manufacturer_index(&data("fuji/index.yaml"), bodies)
        .expect_err("store descriptors with different titles must fail");
    assert!(error.to_string().contains("metadata differs"));
}

#[test]
fn activity_titles_must_not_be_empty() {
    let activities = "            - { id: camera.test.empty, version: 1, displayRole: connecting, title: '   ', defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    let error = ResolvedManufacturerIndex::from_yaml(&activity_index(
        activities,
        "            - bleConnect: {}",
    ))
    .expect_err("establishment activity titles must contain display text");
    assert!(error.to_string().contains("title must not be empty"));

    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  app:
    activities:
      - { id: camera.test.empty, version: 1, displayRole: connecting, title: '', defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: empty } }
"#;
    let error = camera_config::CameraManifest::from_yaml(body)
        .expect_err("host activity titles must contain display text");
    assert!(error.to_string().contains("title must not be empty"));
}

#[test]
fn merged_establishment_and_connection_activity_ids_must_be_unique() {
    let activities = "            - { id: camera.test.shared, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 1 } }";
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  ble:
    establishment: test
    activities:
      - { id: camera.test.shared, version: 2, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, hostCheckpoint: { name: connected } }
"#;
    let error = ConfigStore::from_manufacturer_index(
        &activity_index(activities, "            - bleConnect: {}"),
        BTreeMap::from([("tm1".to_string(), body.to_string())]),
    )
    .expect_err("the merged activity list cannot contain duplicate ids");
    assert!(error
        .to_string()
        .contains("duplicates an activity in referenced establishment 'test'"));
}

// ---------------------------------------------------------------------------
// Wi-Fi handoff policy (§11.31)
// ---------------------------------------------------------------------------

/// The policy the Fuji index declares on both Wi-Fi AP plans. The values equal
/// the constants the shipped iOS consumer hard-codes today.
fn fuji_seed_wifi_handoff(mechanism: &str) -> WifiHandoffPolicy {
    WifiHandoffPolicy {
        max_attempts: 2,
        retry_delay_ms: 2000,
        join: WifiJoinPolicy {
            settle_ms: 4000,
            association_timeout_ms: 20000,
            expiry: (mechanism == "legacy-app-establish-wifi-ap").then(|| WifiJoinExpiryPolicy {
                gatt: "A68E3F66-0FCC-4395-8D4C-AA980B5877FA".into(),
                value: "0000".into(),
                interval_ms: 1000,
            }),
        },
        session_open: SessionOpenPolicy {
            settle_ms: 3000,
            max_attempts: 2,
            retry_delay_ms: 2000,
        },
    }
}

#[test]
fn fuji_wifi_establishments_declare_wifi_handoff_policy() {
    let index = real_index();
    for model_id in ["gfx100ii", "xa7", "fuji-generic"] {
        let model = index
            .models
            .iter()
            .find(|m| m.id == model_id)
            .unwrap_or_else(|| panic!("{model_id} is indexed"));
        let ble = model
            .ble
            .as_ref()
            .expect("Fuji bodies inherit the BLE block");
        for mechanism in ["ble-establish-wifi-ap", "legacy-app-establish-wifi-ap"] {
            let plan = ble
                .establishment(mechanism)
                .unwrap_or_else(|| panic!("{model_id} resolves {mechanism}"));
            assert_eq!(
                plan.wifi_handoff,
                Some(fuji_seed_wifi_handoff(mechanism)),
                "{model_id} {mechanism}"
            );
        }
        for mechanism in [
            "ble-pair",
            "ble-wake",
            "ble-reconnect",
            "legacy-app-pair",
            "legacy-app-reconnect",
        ] {
            let plan = ble
                .establishment(mechanism)
                .unwrap_or_else(|| panic!("{model_id} resolves {mechanism}"));
            assert_eq!(plan.wifi_handoff, None, "{model_id} {mechanism}");
        }
        let usb = model
            .usb
            .as_ref()
            .expect("Fuji bodies inherit the USB block");
        let plan = usb
            .establishment("usb-claim-open")
            .expect("usb-claim-open resolves");
        assert_eq!(plan.wifi_handoff, None, "{model_id} usb-claim-open");
    }
}

/// A one-family index whose only plan carries the given `wifiHandoff` lines.
/// `handoff` is indented to sit under the plan (10 spaces).
fn wifi_handoff_index(handoff: &str) -> String {
    format!(
        r#"
manufacturer: TESTCO
families:
  test:
    ble:
      gatt: {{}}
      advert: {{}}
      establishments:
        test:
          mechanism: test
          activities:
            - {{ id: camera.test.connect, version: 1, displayRole: connecting, defaultExpectedDurationMs: 1, interactionRequired: false, executorSpan: {{ sequence: steps, startStep: 0, endStepExclusive: 1 }} }}
          steps:
            - bleConnect: {{}}
{handoff}
models:
  - id: tm1
    displayName: Test
    inherits: [test]
    manifest: tm1.yaml
"#
    )
}

const VALID_WIFI_HANDOFF: &str = "          wifiHandoff:
            maxAttempts: 2
            retryDelayMs: 2000
            join: { settleMs: 4000, associationTimeoutMs: 20000 }
            sessionOpen: { settleMs: 3000, maxAttempts: 2, retryDelayMs: 2000 }";

fn tm1_wifi_handoff(index: &ResolvedManufacturerIndex) -> Option<WifiHandoffPolicy> {
    index.models[0]
        .ble
        .as_ref()
        .unwrap()
        .establishment("test")
        .unwrap()
        .wifi_handoff
        .clone()
}

#[test]
fn wifi_handoff_accepts_zero_settles_and_delays() {
    let index = ResolvedManufacturerIndex::from_yaml(&wifi_handoff_index(
        "          wifiHandoff:
            maxAttempts: 1
            retryDelayMs: 0
            join: { settleMs: 0, associationTimeoutMs: 1 }
            sessionOpen: { settleMs: 0, maxAttempts: 1, retryDelayMs: 0 }",
    ))
    .expect("zero settles and delays are valid");
    assert_eq!(
        tm1_wifi_handoff(&index),
        Some(WifiHandoffPolicy {
            max_attempts: 1,
            retry_delay_ms: 0,
            join: WifiJoinPolicy {
                settle_ms: 0,
                association_timeout_ms: 1,
                expiry: None,
            },
            session_open: SessionOpenPolicy {
                settle_ms: 0,
                max_attempts: 1,
                retry_delay_ms: 0,
            },
        })
    );
}

#[test]
fn wifi_handoff_rejects_invalid_join_expiry() {
    let uuid = "00002A25-0000-1000-8000-00805F9B34FB";
    for (expiry, field) in [
        (
            format!(r#"gatt: {uuid}, value: "00", intervalMs: 0"#),
            "intervalMs",
        ),
        (
            format!(r#"gatt: {uuid}, value: "0", intervalMs: 1000"#),
            "value",
        ),
        (
            format!(r#"gatt: {uuid}, value: "", intervalMs: 1000"#),
            "value",
        ),
        (
            format!(r#"gatt: {uuid}, value: "0z", intervalMs: 1000"#),
            "value",
        ),
        (
            r#"gatt: missing, value: "00", intervalMs: 1000"#.into(),
            "gatt",
        ),
    ] {
        let handoff = VALID_WIFI_HANDOFF.replace(
            "associationTimeoutMs: 20000",
            &format!("associationTimeoutMs: 20000, expiry: {{ {expiry} }}"),
        );
        let error = ResolvedManufacturerIndex::from_yaml(&wifi_handoff_index(&handoff))
            .expect_err("an invalid expiry observation must not load");
        assert!(matches!(error, ConfigError::Validation { path, .. }
            if path.ends_with(&format!("wifiHandoff.join.expiry.{field}"))));
    }
}

#[test]
fn wifi_handoff_rejects_zero_bounds() {
    let cases = [
        (
            "maxAttempts: 2\n",
            "maxAttempts: 0\n",
            "wifiHandoff.maxAttempts",
        ),
        (
            "associationTimeoutMs: 20000",
            "associationTimeoutMs: 0",
            "wifiHandoff.join.associationTimeoutMs",
        ),
        (
            "settleMs: 3000, maxAttempts: 2",
            "settleMs: 3000, maxAttempts: 0",
            "wifiHandoff.sessionOpen.maxAttempts",
        ),
    ];
    for (from, to, field) in cases {
        let handoff = VALID_WIFI_HANDOFF.replacen(from, to, 1);
        assert_ne!(handoff, VALID_WIFI_HANDOFF, "fixture must contain {from:?}");
        let error = ResolvedManufacturerIndex::from_yaml(&wifi_handoff_index(&handoff))
            .expect_err("a zero bound must fail");
        assert!(
            matches!(
                &error,
                ConfigError::Validation { path, message }
                    if path == &format!("models.tm1.establishments.test.{field}")
                        && message.contains("greater than zero")
            ),
            "{field}: got {error}"
        );
    }
}

#[test]
fn wifi_handoff_rejects_unknown_and_missing_fields() {
    let cases = [
        // A misspelled field inside each record.
        VALID_WIFI_HANDOFF.replacen("retryDelayMs: 2000\n", "retryDelay: 2000\n", 1),
        VALID_WIFI_HANDOFF.replacen("settleMs: 4000", "settleMs: 4000, pollMs: 1000", 1),
        VALID_WIFI_HANDOFF.replacen("settleMs: 3000", "settleMs: 3000, timeoutMs: 1", 1),
        // A missing required value in each record.
        VALID_WIFI_HANDOFF.replacen("            maxAttempts: 2\n", "", 1),
        VALID_WIFI_HANDOFF.replacen(", associationTimeoutMs: 20000", "", 1),
        VALID_WIFI_HANDOFF.replacen(", retryDelayMs: 2000 }", " }", 1),
        // A missing nested record.
        VALID_WIFI_HANDOFF.replacen(
            "\n            sessionOpen: { settleMs: 3000, maxAttempts: 2, retryDelayMs: 2000 }",
            "",
            1,
        ),
    ];
    for handoff in cases {
        assert_ne!(
            handoff, VALID_WIFI_HANDOFF,
            "each case must change the fixture"
        );
        let error = ResolvedManufacturerIndex::from_yaml(&wifi_handoff_index(&handoff))
            .expect_err("unknown or missing fields must fail");
        assert!(
            error.to_string().contains("typed ble decode"),
            "{handoff}\ngot: {error}"
        );
    }
}

#[test]
fn establishment_block_rejects_unknown_keys() {
    // A misspelled block name must fail at load, not drop the policy.
    let handoff = VALID_WIFI_HANDOFF.replacen("wifiHandoff:", "wifihandoff:", 1);
    let error = ResolvedManufacturerIndex::from_yaml(&wifi_handoff_index(&handoff))
        .expect_err("an unknown establishment key must fail");
    assert!(
        error.to_string().contains("unknown field `wifihandoff`"),
        "got: {error}"
    );
}

#[test]
fn wifi_handoff_on_usb_establishment_is_rejected() {
    let original = data("fuji/index.yaml");
    let yaml = original.replacen(
        "          mechanism: usb-claim-open\n",
        "          mechanism: usb-claim-open
          wifiHandoff:
            maxAttempts: 2
            retryDelayMs: 2000
            join: { settleMs: 4000, associationTimeoutMs: 20000 }
            sessionOpen: { settleMs: 3000, maxAttempts: 2, retryDelayMs: 2000 }
",
        1,
    );
    assert_ne!(yaml, original, "fixture replacement must find the USB plan");
    let error =
        ResolvedManufacturerIndex::from_yaml(&yaml).expect_err("a USB plan has no Wi-Fi handoff");
    assert!(
        matches!(
            &error,
            ConfigError::Validation { path, message }
                if path.ends_with("usb.establishments.usb-claim-open.wifiHandoff")
                    && message.contains("USB")
        ),
        "got: {error}"
    );
}

#[test]
fn wifi_handoff_family_layer_overrides_scalar() {
    // A per-body value is an extra family layer: later families in
    // `inherits` override scalars and keep the rest of the block.
    let yaml = wifi_handoff_index(VALID_WIFI_HANDOFF).replacen(
        "models:\n",
        "  slowJoin:
    ble:
      establishments:
        test:
          wifiHandoff:
            join: { settleMs: 9000 }
models:
",
        1,
    );
    let yaml = yaml.replacen("inherits: [test]", "inherits: [test, slowJoin]", 1);
    let index = ResolvedManufacturerIndex::from_yaml(&yaml).expect("override layer loads");
    let mut expected = fuji_seed_wifi_handoff("ble-establish-wifi-ap");
    expected.join.settle_ms = 9000;
    assert_eq!(tm1_wifi_handoff(&index), Some(expected));
}
