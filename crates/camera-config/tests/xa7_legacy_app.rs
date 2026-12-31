use std::collections::BTreeSet;
use std::path::PathBuf;

use camera_config::index::{FamilyBleBlock, ResolvedManufacturerIndex, Step};
use camera_config::{
    CameraManifest, CaptureSource, DescriptorValue, ModeEntryExecution, PayloadForm,
    PropertyAccess, PropertyDispositionKind, SocketRole, WireFraming,
};

fn body_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data/fuji/xa7/xa7.yaml");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn xa7_ble() -> FamilyBleBlock {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data/fuji/index.yaml");
    let yaml = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    ResolvedManufacturerIndex::from_yaml(&yaml)
        .expect("Fuji index loads")
        .models
        .into_iter()
        .find(|model| model.id == "xa7")
        .expect("X-A7 model")
        .ble
        .expect("X-A7 BLE block")
}

fn xa7_plan_steps(mechanism: &str) -> Vec<Step> {
    xa7_ble()
        .establishment(mechanism)
        .unwrap_or_else(|| panic!("X-A7 {mechanism} plan"))
        .steps
        .clone()
}

/// The step paths of a plan's strict (non-tolerant) steps.
fn strict_paths(steps: &[Step]) -> Vec<String> {
    steps
        .iter()
        .enumerate()
        .filter(|(_, step)| !step.options().tolerant)
        .map(|(index, step)| format!("steps[{index}].{}", step.verb_name()))
        .collect()
}

#[test]
fn xa7_legacy_app_manifest_maps_the_feature_modes() {
    let yaml = body_text();
    let manifest = CameraManifest::from_yaml(&yaml).expect("X-A7 manifest loads");
    let connection = manifest
        .connections
        .get("legacy-app")
        .expect("legacy app connection");
    assert_eq!(connection.init_shape.as_deref(), Some("legacyApp82"));
    assert_eq!(connection.command_framing, Some(WireFraming::Usb));
    assert_eq!(connection.event_framing, Some(WireFraming::Usb));
    let bindings = connection.bindings.as_ref().expect("three socket roles");
    assert_eq!(bindings.port_for(SocketRole::Command), Some(55740));
    assert_eq!(bindings.port_for(SocketRole::Event), Some(55741));
    assert_eq!(bindings.port_for(SocketRole::LiveView), Some(55742));

    let targets = connection
        .entries
        .iter()
        .map(|entry| entry.to.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        targets,
        BTreeSet::from([
            "firmware-update",
            "gps-assist",
            "mode-mismatch-cleanup",
            "photo-receiver",
            "photo-viewer",
            "remote-photo-view",
            "remote-shooting",
            "reserved-photo-receive",
        ])
    );
    assert!(connection.entries.iter().all(|entry| matches!(
        entry.execution,
        ModeEntryExecution::Ptp { ref steps } if !steps.is_empty()
    )));
}

#[test]
fn xa7_viewer_and_remote_paths_keep_the_declared_operations() {
    let manifest = CameraManifest::from_yaml(&body_text()).expect("X-A7 manifest loads");
    assert!(
        manifest.validate().is_empty(),
        "unexpected lints: {:?}",
        manifest.validate()
    );
    let connection = &manifest.connections["legacy-app"];
    for target in ["photo-receiver", "photo-viewer", "gps-assist"] {
        let entry = connection
            .entries
            .iter()
            .find(|entry| entry.to == target)
            .unwrap_or_else(|| panic!("missing {target} entry"));
        let steps = entry.ptp_steps().unwrap();
        assert_eq!(steps[0].get_prop.as_deref(), Some("0xd212"), "{target}");
        assert_eq!(steps[0].captures.len(), 1, "{target}");
        assert_eq!(steps[0].captures[0].bind, "cameraFunctionMode", "{target}");
        assert_eq!(
            steps[0].captures[0].source,
            CaptureSource::RecordMember,
            "{target}"
        );
        assert_eq!(
            steps[0].captures[0].member.as_deref(),
            Some("0xdf00"),
            "{target}"
        );
    }

    let viewer = connection
        .entries
        .iter()
        .find(|entry| entry.to == "photo-viewer")
        .unwrap();
    let steps = viewer.ptp_steps().unwrap();
    let neutral_four = steps[1].if_step.as_ref().expect("DF00=4 branch");
    assert_eq!(neutral_four.equals, 4);
    assert_eq!(neutral_four.then_steps[0].value, Some(9.into()));
    let neutral_six = neutral_four.else_steps[0]
        .if_step
        .as_ref()
        .expect("DF00=6 branch");
    assert_eq!(neutral_six.equals, 6);
    assert_eq!(neutral_six.then_steps[0].value, Some(9.into()));
    assert_eq!(neutral_six.else_steps[0].value, Some(2.into()));
    assert_eq!(steps[2].get_prop.as_deref(), Some("0xdf22"));
    assert_eq!(steps[3].value, Some(5.into()));

    for code in [
        "0x1001", "0x1007", "0x1008", "0x1009", "0x100a", "0x1014", "0x1015", "0x1016", "0x1018",
        "0x101c",
    ] {
        assert!(manifest.operations.contains_key(code), "missing {code}");
    }

    let live_status = manifest
        .properties
        .get("0xd212")
        .expect("0xd212 liveStatus property");
    let payload = live_status.payload.as_ref().expect("0xd212 payload");
    assert_eq!(payload.form, PayloadForm::RecordStream);
    let member_codes: Vec<&str> = payload.members.iter().map(|m| m.code().as_str()).collect();
    assert_eq!(
        member_codes,
        ["0xdf00", "0xd220", "0xd222", "0xd52f", "0xd400", "0xd401"]
    );
    assert!(
        !manifest.properties.contains_key("0xd401"),
        "0xd401 must not be fabricated as a top-level property"
    );

    let df00 = &manifest.properties["0xdf00"];
    assert!(df00.dispositions.iter().any(|d| {
        d.disposition == PropertyDispositionKind::DirectReadRefused
            && d.response_code.as_deref() == Some("0x2007")
            && d.connections == ["legacy-app"]
    }));
    for code in ["0xdf00", "0xdf01", "0xdf22", "0xdf24"] {
        assert!(
            manifest.properties[code].dispositions.iter().any(|d| {
                d.disposition == PropertyDispositionKind::DescriptorUnsupported
                    && d.connections == ["legacy-app"]
            }),
            "missing descriptorUnsupported on {code}"
        );
    }
}

#[test]
fn xa7_init_contract_fails_closed_on_shape_drift() {
    let missing_ip = body_text().replacen("        clientIpv4: legacyAppClientIpv4\n", "", 1);
    assert!(CameraManifest::from_yaml(&missing_ip)
        .unwrap_err()
        .to_string()
        .contains("clientIpv4"));

    let wrong_width = body_text().replacen(
        "      nameFieldByteCount: 54",
        "      nameFieldByteCount: 26",
        1,
    );
    assert!(CameraManifest::from_yaml(&wrong_width)
        .unwrap_err()
        .to_string()
        .contains("nameFieldByteCount"));
}

#[test]
fn xa7_manifest_contains_only_public_relative_evidence_paths() {
    let yaml = body_text();
    let manifest = CameraManifest::from_yaml(&yaml).expect("X-A7 manifest loads");
    assert_eq!(
        manifest.evidence["legacyApp4102"].path,
        "evidence/LEGACY_APP_4_10_2.md"
    );
    assert_eq!(
        manifest.evidence["fw132Sitting20261230"].path,
        "evidence/XA7_FW132_SITTING_20261230.md"
    );
    for (key, entry) in &manifest.evidence {
        let path = PathBuf::from(&entry.path);
        assert!(path.is_relative(), "evidence {key} path must be relative");
        assert!(
            !entry.path.starts_with('~'),
            "evidence {key} uses home path"
        );
    }
    for code in [
        "0x1004", "0x1006", "0x100e", "0x101b", "0x9020", "0x9021", "0x9022", "0x9026", "0x9027",
        "0x902b", "0x902c", "0x902d", "0x902e",
    ] {
        assert!(
            manifest.operations.contains_key(code),
            "missing fw 1.32 verified operation {code}"
        );
    }
    let media = manifest.media.as_ref().expect("X-A7 media table");
    for code in ["0x3801", "0xb982", "0xb103"] {
        assert!(
            media.formats.contains_key(code),
            "missing verified media format {code}"
        );
    }
}

/// The legacy vendor mobile app continues past read and CCCD error callbacks,
/// so the registration plan tolerates them too. The strict steps are the
/// connection setup, the pairing-key and name writes, the peripheral-name
/// step, the serial and SSID reads, and the AP-state subscribe and tail
/// AP-state read that guard against a dropped link, each with a comment in
/// the index giving its reason.
#[test]
fn xa7_registration_tolerates_what_the_legacy_app_tolerates() {
    let pair = xa7_plan_steps("legacy-app-pair");
    assert_eq!(pair.len(), 29, "registration plan has 29 steps");
    assert_eq!(
        strict_paths(&pair),
        [
            "steps[0].bleConnect",
            "steps[1].bleDelay",
            "steps[3].bleDiscoverServices",
            "steps[4].bleWrite",
            "steps[5].bleWrite",
            "steps[7].blePeripheralName",
            "steps[8].bleWrite",
            "steps[9].bleRead",
            "steps[10].bleRead",
            "steps[22].bleSubscribe",
            "steps[27].bleRead",
        ]
    );
    let ble = xa7_ble();
    let subscribed_uuids: Vec<&str> = pair
        .iter()
        .filter_map(|step| match step {
            Step::BleSubscribe(sub) => Some(sub.gatt.as_str()),
            _ => None,
        })
        .collect();
    let expected_uuids: Vec<&str> = [
        "apState",
        "transferState",
        "dateSyncState",
        "locationSyncState",
        "firmwareUpdateState",
    ]
    .into_iter()
    .map(|key| ble.gatt[key].as_str())
    .collect();
    assert_eq!(
        subscribed_uuids, expected_uuids,
        "SSID is read-only with no 0x2902 descriptor and must not be subscribed (#622)"
    );
    for (index, capture) in [
        (11, "reservationAfterShooting"),
        (12, "pairedSmartDeviceCount"),
        (13, "firmware"),
    ] {
        let Step::BleRead(read) = &pair[index] else {
            panic!("steps[{index}] is a bleRead");
        };
        assert!(read.opts.tolerant, "steps[{index}] is tolerant");
        assert_eq!(read.capture_as, capture, "steps[{index}] capture");
    }
    assert!(
        pair.iter().all(|step| step.options().confirms.is_none()),
        "no step claims to confirm registration (#355)"
    );

    let reconnect = xa7_plan_steps("legacy-app-reconnect");
    assert_eq!(
        format!("{reconnect:?}"),
        format!("{pair:?}"),
        "reconnect replays the registration steps"
    );
}

#[test]
fn xa7_ap_launch_plan_writes_persisted_pairing_key_before_subscribe() {
    let ble = xa7_ble();
    let plan = ble
        .establishment("legacy-app-establish-wifi-ap")
        .expect("X-A7 AP launch plan");
    assert_eq!(plan.params, ["launchMode"]);
    assert_eq!(plan.steps.len(), 7);
    assert_eq!(plan.activities.len(), 1);
    let camera_config::ConnectionActivityBinding::ExecutorSpan(binding) =
        &plan.activities[0].binding
    else {
        panic!("AP launch activity must bind an executorSpan");
    };
    assert_eq!(binding.executor_span.start_step, 0);
    assert_eq!(binding.executor_span.end_step_exclusive, 7);
    let Step::BleWrite(key_write) = &plan.steps[2] else {
        panic!("steps[2] must write the pairing key");
    };
    assert_eq!(key_write.gatt, ble.gatt["pairingKey"]);
    assert!(matches!(
        &key_write.value,
        camera_config::index::StepValue::Captured { captured, .. } if captured == "pairingKeyBytes"
    ));
    assert!(
        matches!(&plan.steps[3], Step::BleSubscribe(sub) if sub.gatt == ble.gatt["apState"]),
        "AP-state subscribe follows the pairing-key write"
    );
}

#[test]
fn xa7_active_mode_df01_steps_carry_30s_timeout_and_hardware_initial_values() {
    let manifest = CameraManifest::from_yaml(&body_text()).expect("X-A7 manifest loads");
    let entries = &manifest.connections["legacy-app"].entries;

    let mut active_df01_count = 0usize;
    fn collect_df01_timeouts(steps: &[camera_config::Step], out: &mut Vec<Option<u32>>) {
        for step in steps {
            if step.set_prop.as_deref() == Some("0xdf01") {
                out.push(step.timeout_ms);
            }
            if let Some(if_step) = &step.if_step {
                collect_df01_timeouts(&if_step.then_steps, out);
                collect_df01_timeouts(&if_step.else_steps, out);
            }
        }
    }

    for (mode, expected_count) in [
        ("photo-receiver", 3),
        ("photo-viewer", 3),
        ("gps-assist", 3),
        ("remote-shooting", 1),
        ("remote-photo-view", 1),
        ("reserved-photo-receive", 1),
        ("firmware-update", 1),
    ] {
        let entry = entries
            .iter()
            .find(|entry| entry.to == mode)
            .unwrap_or_else(|| panic!("missing {mode} entry"));
        let mut timeouts = Vec::new();
        collect_df01_timeouts(entry.ptp_steps().unwrap(), &mut timeouts);
        assert_eq!(timeouts.len(), expected_count, "{mode} 0xdf01 step count");
        assert!(
            timeouts.iter().all(|timeout| *timeout == Some(30_000)),
            "{mode} 0xdf01 steps must declare timeoutMs: 30000, got {timeouts:?}"
        );
        active_df01_count += timeouts.len();
    }
    assert_eq!(active_df01_count, 13);

    let cleanup = entries
        .iter()
        .find(|entry| entry.to == "mode-mismatch-cleanup")
        .expect("mode-mismatch-cleanup entry");
    let mut cleanup_timeouts = Vec::new();
    collect_df01_timeouts(cleanup.ptp_steps().unwrap(), &mut cleanup_timeouts);
    assert_eq!(cleanup_timeouts, vec![None]);

    assert_eq!(
        manifest.properties["0xdf00"].initial_value,
        Some(DescriptorValue::Int(4))
    );
    assert_eq!(
        manifest.properties["0xdf01"].access,
        Some(PropertyAccess::ReadWrite)
    );
    assert_eq!(
        manifest.properties["0xdf22"].initial_value,
        Some(DescriptorValue::Int(5))
    );
    assert_eq!(
        manifest.properties["0xdf24"].initial_value,
        Some(DescriptorValue::Int(0x0002_0009))
    );
}

#[test]
fn ptp_step_timeout_ms_parses_on_wire_ops_and_rejects_zero_or_non_wire_verbs() {
    fn manifest_with_step(step_yaml: &str) -> String {
        format!(
            r#"schema: camera-config/v1
camera: {{ manufacturer: Test, model: TimeoutBody }}
properties:
  "0xdf01": {{ name: functionMode, type: u16, access: readWrite, initialValue: 0 }}
  "0xdf2a": {{ name: echoProp, type: u16, access: readWrite, initialValue: 0 }}
operations:
  "0x1001": {{ name: GetDeviceInfo, owner: standard-ptp }}
modes:
  active: {{ capabilities: [] }}
connections:
  app:
    kind: ptpip
    commandFraming: standard
    bindings: {{ host: 192.168.0.1, command: 15740, event: 15741 }}
    modes: [active]
    entries:
      - to: active
        steps:
{step_yaml}
"#
        )
    }

    // Valid on all four wire-op verbs.
    let valid_yaml = manifest_with_step(
        r#"          - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
          - { getProp: "0xdf01", timeoutMs: 15000 }
          - { readEcho: "0xdf2a", timeoutMs: 25000 }
          - { sendOp: "0x1001", timeoutMs: 45000 }"#,
    );
    let manifest = CameraManifest::from_yaml(&valid_yaml).expect("valid wire-op timeoutMs");
    let steps = manifest.connections["app"].entries[0].ptp_steps().unwrap();
    assert_eq!(
        steps.iter().map(|step| step.timeout_ms).collect::<Vec<_>>(),
        vec![Some(30_000), Some(15_000), Some(25_000), Some(45_000)]
    );

    // Rejected when timeoutMs == 0.
    for zero_step in [
        r#"          - { setProp: "0xdf01", value: 9, timeoutMs: 0 }"#,
        r#"          - { getProp: "0xdf01", timeoutMs: 0 }"#,
        r#"          - { readEcho: "0xdf2a", timeoutMs: 0 }"#,
        r#"          - { sendOp: "0x1001", timeoutMs: 0 }"#,
    ] {
        let error = CameraManifest::from_yaml(&manifest_with_step(zero_step))
            .expect_err("timeoutMs: 0 must be rejected");
        assert!(
            error.to_string().contains("timeoutMs must be > 0"),
            "unexpected error for {zero_step}: {error}"
        );
    }

    // Rejected on non-wire-op verbs.
    let non_wire_cases = [
        (
            "awaitUntil",
            r#"          - timeoutMs: 30000
            awaitUntil:
              source: { poll: "0xdf01" }
              until: { prop: "0xdf01", eq: 1 }
              timeoutMs: 5000"#,
        ),
        (
            "if",
            r#"          - timeoutMs: 30000
            if:
              slot: mode
              equals: 1
              then: [{ setProp: "0xdf01", value: 1 }]"#,
        ),
        (
            "retry",
            r#"          - timeoutMs: 30000
            retry:
              whenResponseCodes: ["0x2019"]
              maxAttempts: 2
              steps: [{ setProp: "0xdf01", value: 1 }]"#,
        ),
        (
            "loop",
            r#"          - timeoutMs: 30000
            loop:
              chunk:
                total: totalSize
                size: 1024
                offsetBind: offset
                lengthBind: length
                body: [{ sendOp: "0x1001" }]"#,
        ),
        (
            "openChannel",
            r#"          - { sendOp: "0x1001" }
          - { openChannel: event, timeoutMs: 30000 }"#,
        ),
        (
            "closeSession",
            r#"          - { closeSession: {}, timeoutMs: 30000 }"#,
        ),
        (
            "reopenSession",
            r#"          - { reopenSession: {}, timeoutMs: 30000 }"#,
        ),
    ];

    for (verb, step_yaml) in non_wire_cases {
        let error = CameraManifest::from_yaml(&manifest_with_step(step_yaml))
            .expect_err(&format!("timeoutMs must be rejected on {verb}"));
        assert!(
            error
                .to_string()
                .contains("timeoutMs is valid only for setProp, getProp, readEcho, or sendOp"),
            "unexpected error for {verb}: {error}"
        );
    }
}
