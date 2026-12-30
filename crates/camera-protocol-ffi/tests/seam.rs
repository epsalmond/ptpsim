//! Exercises the FFI seam against the REAL camera-config-data files — the proof
//! that the `(connection, mode)` surface works end-to-end before Swift bindings.

use camera_protocol_ffi::*;
use std::path::PathBuf;

fn data(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

fn store() -> std::sync::Arc<ConfigStore> {
    ConfigStore::from_bundle(
        data("fuji/gfx100ii/gfx100ii.yaml"),
        Some(data("fuji/fuji.yaml")),
    )
    .expect("bundle loads")
}

fn consolidated_store() -> std::sync::Arc<ConfigStore> {
    ConfigStore::from_bundle(
        data("fuji/gfx100ii/gfx100ii.consolidated.yaml"),
        Some(data("fuji/fuji.yaml")),
    )
    .expect("consolidated bundle loads")
}

fn ids(cs: &[ConnectionInfo]) -> Vec<&str> {
    cs.iter().map(|c| c.id.as_str()).collect()
}

#[test]
fn stream_frame_prefix_accepts_only_bounded_wire_lengths() {
    const MAX: u32 = 16 * 1024 * 1024;
    for partial_length in 0..4 {
        assert_eq!(
            inspect_buffered_ptp_ip_frame_prefix(vec![0; partial_length]).unwrap(),
            PtpIpFramePrefix::NeedMore { required_bytes: 4 }
        );
    }
    for declared in [8u32, 68, MAX] {
        assert_eq!(
            inspect_buffered_ptp_ip_frame_prefix(declared.to_le_bytes().to_vec()).unwrap(),
            PtpIpFramePrefix::Ready {
                total_bytes: declared
            }
        );
    }
    for declared in 0u32..8 {
        assert_eq!(
            inspect_buffered_ptp_ip_frame_prefix(declared.to_le_bytes().to_vec()).unwrap_err(),
            PtpIpFrameLengthError::BelowMinimum {
                declared,
                minimum: 8
            }
        );
    }
    const COMPRESSED_HEADER_BYTES: u32 = 12;
    let oversized_data_header = protocol_primitives::fuji_framing::data_frame_header(
        0x1009,
        1,
        MAX + 1 - COMPRESSED_HEADER_BYTES,
    );
    assert_eq!(
        inspect_buffered_ptp_ip_frame_prefix(oversized_data_header.to_vec()).unwrap_err(),
        PtpIpFrameLengthError::AboveMaximum {
            declared: MAX + 1,
            maximum: MAX,
        }
    );
    assert_eq!(
        inspect_buffered_ptp_ip_frame_prefix(u32::MAX.to_le_bytes().to_vec()).unwrap_err(),
        PtpIpFrameLengthError::AboveMaximum {
            declared: u32::MAX,
            maximum: MAX,
        }
    );
}

#[test]
fn stream_frame_prefix_returns_first_wire_frame_size() {
    let first = build_command(PtpFraming::Compressed, 0x1001, 1, vec![]).unwrap();
    let following = ptp_core::encode(&ptp_core::PtpIpPacket::ProbeResponse(
        ptp_core::ProbeResponse,
    ))
    .unwrap();
    let joined = [first.as_slice(), following.as_slice()].concat();
    assert_eq!(
        inspect_buffered_ptp_ip_frame_prefix(joined).unwrap(),
        PtpIpFramePrefix::Ready {
            total_bytes: first.len() as u32
        }
    );
    assert_eq!(
        inspect_buffered_ptp_ip_frame_prefix(following).unwrap(),
        PtpIpFramePrefix::Ready { total_bytes: 8 }
    );
}

#[test]
fn action_catalog_and_resolution_cross_the_hand_written_ffi_seam() {
    let store = consolidated_store();
    let catalog = store.action_catalog();
    assert_eq!(catalog.revision.len(), 64);
    let shutter = catalog
        .actions
        .iter()
        .find(|entry| entry.connection == "wireless-tether" && entry.action_id == "shutter")
        .expect("wireless shutter catalog entry");
    assert_eq!(
        shutter.supported_roles,
        [ActionRole::Initiator, ActionRole::Responder]
    );

    let resolved = store
        .resolve_action_invocation(ActionInvocationRequest {
            catalog_revision: catalog.revision,
            action_id: "shutter".into(),
            connection: "wireless-tether".into(),
            mode: "shooting/stills".into(),
            role: ActionRole::Responder,
            parameters: Vec::new(),
        })
        .unwrap();
    assert_eq!(resolved.role, ActionRole::Responder);
    assert_eq!(resolved.parameters[0].name, "objectCount");
    assert_eq!(resolved.parameters[0].value, 1_u64);
    assert!(matches!(
        resolved.responder_mutation,
        Some(ResponderMutation::EnqueueObjects { ref count_param }) if count_param == "objectCount"
    ));
}

#[test]
fn every_property_transition_variant_crosses_the_hand_written_ffi_seam() {
    let store = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0xd001": { name: result, type: u16, access: readOnly }
connections:
  app:
    actions:
      autofocusLock:
        mode: shooting/stills
        responder:
          params:
            - { name: result, kind: u32, min: 2, max: 3 }
          mutation:
            kind: propertyTransition
            target: "0xd001"
            initial: 1
            terminal: { kind: parameter, parameter: result }
            settleAfterPolls: 2
        triggers: []
      autofocusRelease:
        mode: shooting/stills
        responder:
          params: []
          mutation:
            kind: propertyTransition
            target: "0xd001"
            terminal: { kind: fixed, value: 4 }
        triggers: []
"#
        .into(),
        None,
    )
    .expect("synthetic transition manifest loads");

    let lock = store
        .action("app".into(), ActionVerb::AutofocusLock)
        .expect("lock action");
    assert!(matches!(
        lock.responder.expect("responder").mutation,
        ResponderMutation::PropertyTransition {
            target: 0xd001,
            initial: Some(1),
            terminal: PropertyTransitionTerminal::Parameter { ref parameter },
            settle_after_polls: 2,
        } if parameter == "result"
    ));

    let release = store
        .action("app".into(), ActionVerb::AutofocusRelease)
        .expect("release action");
    assert!(matches!(
        release.responder.expect("responder").mutation,
        ResponderMutation::PropertyTransition {
            target: 0xd001,
            initial: None,
            terminal: PropertyTransitionTerminal::Fixed { value: 4 },
            settle_after_polls: 0,
        }
    ));

    let catalog = store.action_catalog();
    let resolved = store
        .resolve_action_invocation(ActionInvocationRequest {
            catalog_revision: catalog.revision,
            action_id: "autofocusLock".into(),
            connection: "app".into(),
            mode: "shooting/stills".into(),
            role: ActionRole::Responder,
            parameters: vec![ActionArgument {
                name: "result".into(),
                value: ActionValue::U64 { value: 3 },
            }],
        })
        .expect("responder invocation resolves");
    assert!(matches!(
        resolved.responder_mutation,
        Some(ResponderMutation::PropertyTransition {
            target: 0xd001,
            terminal: PropertyTransitionTerminal::Parameter { ref parameter },
            ..
        }) if parameter == "result"
    ));
}

fn assert_observation_mirror_matches_kind(record: &ObservationRecord) {
    assert!(matches!(
        (&record.kind, &record.value),
        (
            ObservationKind::BundleHeader,
            ObservationValue::BundleHeader { .. }
        ) | (
            ObservationKind::Lifecycle,
            ObservationValue::Lifecycle { .. }
        ) | (ObservationKind::BleGatt, ObservationValue::BleGatt { .. })
            | (
                ObservationKind::PtpTransaction,
                ObservationValue::PtpTransaction { .. }
            )
            | (ObservationKind::PtpEvent, ObservationValue::PtpEvent { .. })
            | (
                ObservationKind::HttpExchange,
                ObservationValue::HttpExchange { .. }
            )
            | (
                ObservationKind::Capability,
                ObservationValue::Capability { .. }
            )
            | (
                ObservationKind::ActionInvocation,
                ObservationValue::ActionInvocation { .. }
            )
            | (
                ObservationKind::PushFrame,
                ObservationValue::PushFrame { .. }
            )
    ));
}

#[test]
fn every_observation_variant_has_a_complete_hand_written_ffi_mirror() {
    let mut kinds = Vec::new();
    for fixture in [
        "observations/fixtures/positive/ptpip-lifecycle-retry.jsonl",
        "observations/fixtures/positive/pcss-500d-write-readback.jsonl",
        "observations/fixtures/positive/usb-descriptor.jsonl",
        "observations/fixtures/positive/shared-action-roles.jsonl",
        "observations/fixtures/positive/push-frames-multi-stream.jsonl",
    ] {
        for line in data(fixture).lines().filter(|line| !line.is_empty()) {
            let mapped = parse_observation_record(line.to_string()).unwrap();
            let round_trip: serde_json::Value =
                serde_json::from_str(&mapped.canonical_json).unwrap();
            assert_eq!(round_trip["schema"], "camera-observation/v1");
            assert_observation_mirror_matches_kind(&mapped);
            kinds.push(mapped.kind);
        }
    }

    let common = serde_json::json!({
        "schema": "camera-observation/v1",
        "runId": "ffi-run",
        "recordId": "record",
        "ordinal": 1,
        "context": {"connection":"test","mode":"test","state":"test"},
        "time": {"clock":"mono","value":1},
        "epistemic": {"class":"directObservation","confidence":"exact"}
    });
    let mut ble = common.clone();
    let object = ble.as_object_mut().unwrap();
    object.insert("kind".into(), serde_json::json!("bleGatt"));
    object.insert("connectionInstance".into(), serde_json::json!("ble"));
    object.insert("operation".into(), serde_json::json!("read"));
    object.insert("service".into(), serde_json::json!("service"));
    object.insert("characteristic".into(), serde_json::json!("characteristic"));
    object.insert("outcome".into(), serde_json::json!("ok"));
    kinds.push(parse_observation_record(ble.to_string()).unwrap().kind);

    let mut event = common.clone();
    let object = event.as_object_mut().unwrap();
    object.insert("kind".into(), serde_json::json!("ptpEvent"));
    object.insert("connectionInstance".into(), serde_json::json!("event"));
    object.insert("session".into(), serde_json::json!("session"));
    object.insert("endpointSet".into(), serde_json::json!("event"));
    object.insert("transactionId".into(), serde_json::json!(0));
    object.insert(
        "transactionRecordId".into(),
        serde_json::json!("transaction"),
    );
    object.insert("event".into(), serde_json::json!("0xc001"));
    let event = parse_observation_record(event.to_string()).unwrap();
    let ObservationValue::PtpEvent { value } = &event.value else {
        panic!("expected typed PTP event")
    };
    assert_eq!(value.transaction_id, 0);
    assert_eq!(value.transaction_record_id.as_deref(), Some("transaction"));
    kinds.push(event.kind);

    let mut http = common;
    let object = http.as_object_mut().unwrap();
    object.insert("kind".into(), serde_json::json!("httpExchange"));
    object.insert("connectionInstance".into(), serde_json::json!("http"));
    object.insert(
        "request".into(),
        serde_json::json!({"method":"GET","target":"/","headers":{}}),
    );
    object.insert(
        "response".into(),
        serde_json::json!({"status":200,"headers":{}}),
    );
    object.insert("outcome".into(), serde_json::json!("ok"));
    kinds.push(parse_observation_record(http.to_string()).unwrap().kind);

    let pcss = data("observations/fixtures/positive/pcss-500d-write-readback.jsonl");
    let mapped = parse_observation_record(pcss.lines().nth(1).unwrap().into()).unwrap();
    let ObservationValue::PtpTransaction { value } = mapped.value else {
        panic!("expected typed PTP transaction")
    };
    assert!(matches!(
        value.evidence_basis,
        Some(ControlEvidenceBasis::WriteProbe)
    ));
    assert!(matches!(
        value.observed_effect,
        Some(ControlObservedEffect::Confirmed)
    ));
    let Some(ObservationReadback::Observed { baseline, .. }) = value.readback else {
        panic!("expected typed observed readback")
    };
    assert_eq!(baseline.canonical_json, "100");

    for expected in [
        ObservationKind::BundleHeader,
        ObservationKind::Lifecycle,
        ObservationKind::BleGatt,
        ObservationKind::PtpTransaction,
        ObservationKind::PtpEvent,
        ObservationKind::HttpExchange,
        ObservationKind::Capability,
        ObservationKind::ActionInvocation,
        ObservationKind::PushFrame,
    ] {
        assert!(kinds.contains(&expected), "missing {expected:?}");
    }
}

/// Every `pushFrame` field crosses the seam with the value from the canonical
/// JSON line, including optional members in both states.
#[test]
fn push_frame_observations_cross_the_hand_written_ffi_seam() {
    let fixture = data("observations/fixtures/positive/push-frames-multi-stream.jsonl");
    // The last frame has distinct nonzero sequence and counter values and a
    // hashed gap, so a mapper that ignored a field cannot pass by accident.
    let line = fixture.lines().nth(6).unwrap();
    let json: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(
        (&json["sequence"], &json["frameCounter"]),
        (&2.into(), &3.into())
    );
    let mapped = parse_observation_record(line.into()).unwrap();
    assert!(matches!(mapped.kind, ObservationKind::PushFrame));
    let ObservationValue::PushFrame { value } = mapped.value else {
        panic!("expected typed push frame")
    };
    assert_eq!(value.common.record_id, json["recordId"]);
    assert_eq!(value.common.ordinal, json["ordinal"]);
    assert_eq!(value.common.context.state, json["context"]["state"]);
    assert_eq!(value.common.time.value, json["time"]["value"]);
    assert_eq!(value.connection_instance, json["connectionInstance"]);
    assert_eq!(value.stream, json["stream"]);
    assert_eq!(value.sequence, json["sequence"]);
    assert_eq!(value.frame_counter, json["frameCounter"].as_u64());

    let read = &json["hostRead"];
    assert_eq!(value.host_read.first_read.clock, read["firstRead"]["clock"]);
    assert_eq!(value.host_read.first_read.value, read["firstRead"]["value"]);
    let last = value.host_read.last_read.as_ref().expect("last read");
    assert_eq!(last.clock, read["lastRead"]["clock"]);
    assert_eq!(last.value, read["lastRead"]["value"]);

    let envelope = &json["envelope"];
    assert_eq!(value.envelope.framing, envelope["framing"]);
    assert_eq!(value.envelope.declared_length, envelope["declaredLength"]);
    assert_eq!(value.envelope.body_offset, envelope["bodyOffset"]);
    assert_eq!(
        value.envelope.gap_sha256.as_deref(),
        Some(envelope["gapSha256"].as_str().unwrap())
    );
    assert_eq!(value.envelope.header.length, envelope["header"]["length"]);
    assert_eq!(value.envelope.header.sha256, envelope["header"]["sha256"]);
    assert_eq!(
        value.envelope.header.inline_hex.as_deref(),
        envelope["header"]["inlineHex"].as_str()
    );
    assert!(value.envelope.header.stream_ranges.is_empty());
    assert!(value.envelope.header.ranges.is_empty());

    let body = &json["body"];
    assert_eq!(value.body.media_type, body["mediaType"]);
    assert_eq!(value.body.payload.length, body["payload"]["length"]);
    assert_eq!(value.body.payload.sha256, body["payload"]["sha256"]);
    assert_eq!(value.body.payload.inline_hex, None);
    let range = &body["payload"]["streamRanges"][0];
    assert_eq!(value.body.payload.stream_ranges.len(), 1);
    assert_eq!(value.body.payload.stream_ranges[0].offset, range["offset"]);
    assert_eq!(value.body.payload.stream_ranges[0].length, range["length"]);
    assert_eq!(value.body.payload.stream_ranges[0].sha256, range["sha256"]);
    let image = value.body.image.expect("image geometry");
    assert_eq!(image.width, body["image"]["width"]);
    assert_eq!(image.height, body["image"]["height"]);
    assert_eq!(image.precision, body["image"]["precision"]);
    assert_eq!(image.components, body["image"]["components"]);

    // Absent optional members map to None.
    let mut sparse = json.clone();
    let object = sparse.as_object_mut().unwrap();
    object.remove("frameCounter");
    object["envelope"]
        .as_object_mut()
        .unwrap()
        .remove("gapSha256");
    object["hostRead"]
        .as_object_mut()
        .unwrap()
        .remove("lastRead");
    object["body"].as_object_mut().unwrap().remove("image");
    let sparse = parse_observation_record(sparse.to_string()).unwrap();
    let ObservationValue::PushFrame { value } = sparse.value else {
        panic!("expected typed push frame")
    };
    assert_eq!(value.frame_counter, None);
    assert_eq!(value.envelope.gap_sha256, None);
    assert!(value.host_read.last_read.is_none());
    assert!(value.body.image.is_none());
}

#[test]
fn semantic_observation_assertions_cross_the_hand_written_ffi_seam() {
    let record = serde_json::json!({
        "kind": "capability",
        "schema": "camera-observation/v1",
        "runId": "ffi-semantic",
        "recordId": "property",
        "ordinal": 1,
        "context": {"connection":"synthetic","mode":"test","state":"inventory"},
        "time": {"clock":"ordinal","value":1},
        "epistemic": {"class":"syntheticFixture","confidence":"exact"},
        "subject": {
            "type": "property",
            "code": "0xd001",
            "supported": true,
            "canonicalName": {
                "name": "exposureMode",
                "provenance": {
                    "evidenceReference": "publicName",
                    "epistemic": {"class":"inference","confidence":"medium"}
                }
            },
            "sourceNativeName": {
                "name": "ExposureProgramMode",
                "provenance": {
                    "evidenceReference": "publicNativeName",
                    "epistemic": {"class":"directObservation","confidence":"high"}
                }
            },
            "propertyType": "u128",
            "valueRows": [{
                "value": {"type":"u128","value":"340282366920938463463374607431768211455"},
                "label": "maximum",
                "provenance": {
                    "evidenceReference": "publicValue",
                    "epistemic": {
                        "class":"deterministicReduction",
                        "confidence":"exact",
                        "alternatives":["reserved"],
                        "falsifier":"a capture assigns a different label"
                    }
                }
            }]
        },
        "evidenceBasis": "descriptorOnly",
        "observedEffect": "unknown",
        "readback": {"status":"notObserved","reason":"semantic fixture"}
    });
    let mapped = parse_observation_record(record.to_string()).unwrap();
    let ObservationValue::Capability { value } = mapped.value else {
        panic!("expected capability")
    };
    let ObservationCapabilitySubject::Property {
        canonical_name,
        source_native_name,
        value_rows,
        ..
    } = value.subject
    else {
        panic!("expected property")
    };
    assert_eq!(canonical_name.unwrap().name, "exposureMode");
    assert_eq!(
        source_native_name.unwrap().provenance.evidence_reference,
        "publicNativeName"
    );
    assert_eq!(value_rows.len(), 1);
    assert!(matches!(
        &value_rows[0].value,
        ObservationTypedPropertyValue::U128 { value }
            if value == "340282366920938463463374607431768211455"
    ));
    assert_eq!(
        value_rows[0].provenance.epistemic.alternatives,
        ["reserved"]
    );
}

#[test]
fn durable_semantic_provenance_crosses_the_catalog_ffi_seam() {
    let store = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
evidence:
  publicName: { kind: semantic-assertion }
  publicValue: { kind: semantic-assertion }
semanticAssertions:
  operations:
    "0x9999":
      canonicalName:
        name: semanticOperation
        provenance:
          - evidenceReference: publicName
            epistemic:
              class: inference
              confidence: medium
              alternatives: [candidateOperation]
              falsifier: a capture contradicts the name
  properties:
    "0xd001":
      canonicalName:
        name: semanticProperty
        provenance:
          - evidenceReference: publicName
            epistemic: { class: deterministicReduction, confidence: high }
      sourceNativeName:
        name: NativeProperty
        provenance:
          - evidenceReference: publicName
            epistemic: { class: directObservation, confidence: exact }
      valueRows:
        - value: { type: u128, value: "340282366920938463463374607431768211455" }
          label: maximum
          provenance:
            - evidenceReference: publicValue
              epistemic:
                class: inference
                confidence: low
                alternatives: [reserved]
                falsifier: a public value table assigns another label
operations:
  "0x9999": { name: semanticOperation, kind: advertisedOnly }
properties:
  "0xd001":
    name: semanticProperty
    ptpName: NativeProperty
    type: u128
    access: readOnly
    kind: catalogOnly
"#
        .into(),
        None,
    )
    .expect("semantic ledger manifest loads");

    let operation = store
        .operations()
        .into_iter()
        .find(|operation| operation.code == 0x9999)
        .unwrap();
    assert_eq!(operation.canonical_name_provenance.len(), 1);
    assert_eq!(
        operation.canonical_name_provenance[0].evidence_reference,
        "publicName"
    );

    let property = store
        .properties()
        .into_iter()
        .find(|property| property.code == 0xd001)
        .unwrap();
    assert_eq!(property.canonical_name_provenance.len(), 1);
    assert_eq!(property.source_native_name_provenance.len(), 1);
    assert_eq!(property.semantic_value_rows.len(), 1);
    assert!(matches!(
        &property.semantic_value_rows[0].value,
        ObservationTypedPropertyValue::U128 { value }
            if value == "340282366920938463463374607431768211455"
    ));
    assert_eq!(
        property.semantic_value_rows[0].provenance[0]
            .epistemic
            .alternatives,
        ["reserved"]
    );
}

#[test]
fn init_command_response_decoder_distinguishes_ack_and_fail() {
    let ack = ptp_core::encode(&ptp_core::PtpIpPacket::InitCommandAck(
        ptp_core::InitCommandAck {
            connection_number: 0,
            responder_guid: [0x5a; 16],
            friendly_name: "CAMERA".into(),
            protocol_version: 0x0001_0000,
        },
    ))
    .unwrap();
    match decode_init_command_response(ack).unwrap() {
        InitCommandResponse::Acknowledged {
            connection_number,
            responder_guid,
            friendly_name,
            protocol_version,
        } => {
            assert_eq!(connection_number, 0);
            assert_eq!(responder_guid, vec![0x5a; 16]);
            assert_eq!(friendly_name, "CAMERA");
            assert_eq!(protocol_version, Some(0x0001_0000));
        }
        other => panic!("expected acknowledged response, got {other:?}"),
    }

    let fail = ptp_core::encode(&ptp_core::PtpIpPacket::InitFail(ptp_core::InitFail {
        reason: 0x2019,
    }))
    .unwrap();
    match decode_init_command_response(fail).unwrap() {
        InitCommandResponse::Failed { reason } => assert_eq!(reason, 0x2019),
        other => panic!("expected failed response, got {other:?}"),
    }
}

#[test]
fn init_command_response_decoder_accepts_fixed_pcss_ack() {
    let ack = protocol_primitives::pcss_init_ack_message(0, [0x5a; 16], "GFX100 II").unwrap();
    match decode_init_command_response(ack).unwrap() {
        InitCommandResponse::Acknowledged {
            connection_number,
            responder_guid,
            friendly_name,
            protocol_version,
        } => {
            assert_eq!(connection_number, 0);
            assert_eq!(responder_guid, vec![0x5a; 16]);
            assert_eq!(friendly_name, "GFX100 II");
            assert_eq!(protocol_version, None);
        }
        other => panic!("expected acknowledged response, got {other:?}"),
    }
}

#[test]
fn legacy_app_init_ack_validator_accepts_opaque_tail_and_checks_guid() {
    let expected = vec![0x5a; 16];
    let mut ack = vec![0xa5; 68];
    ack[0..4].copy_from_slice(&68u32.to_le_bytes());
    ack[4..8].copy_from_slice(&2u32.to_le_bytes());
    ack[8..12].copy_from_slice(&1u32.to_le_bytes());
    ack[12..28].copy_from_slice(&expected);

    validate_legacy_app_init_ack(ack.clone(), expected.clone())
        .expect("legacy manufacturer app tail is opaque");
    assert!(decode_init_command_response(ack.clone()).is_err());

    let mut wrong_guid = expected.clone();
    wrong_guid[0] ^= 0xff;
    assert!(validate_legacy_app_init_ack(ack.clone(), wrong_guid).is_err());
    assert!(validate_legacy_app_init_ack(ack[..67].to_vec(), expected).is_err());
}

#[test]
fn init_command_response_decoder_rejects_malformed_fixed_pcss_acks() {
    let valid = protocol_primitives::pcss_init_ack_message(0, [0x5a; 16], "GFX100 II").unwrap();

    let mut nonzero_padding = valid.clone();
    nonzero_padding[67] = 1;
    assert!(decode_init_command_response(nonzero_padding).is_err());

    let mut missing_terminator = valid.clone();
    for byte in &mut missing_terminator[28..] {
        *byte = 0x41;
    }
    assert!(decode_init_command_response(missing_terminator).is_err());

    let mut invalid_utf16 = valid;
    invalid_utf16[28..32].copy_from_slice(&[0x00, 0xd8, 0x00, 0x00]);
    assert!(decode_init_command_response(invalid_utf16).is_err());
}

#[test]
fn init_command_response_decoder_rejects_trailing_standard_bytes() {
    let mut ack = ptp_core::encode(&ptp_core::PtpIpPacket::InitCommandAck(
        ptp_core::InitCommandAck {
            connection_number: 0,
            responder_guid: [0x5a; 16],
            friendly_name: "CAMERA".into(),
            protocol_version: 0x0001_0000,
        },
    ))
    .unwrap();
    ack.extend_from_slice(&[0, 0, 0, 0]);
    let length = ack.len() as u32;
    ack[0..4].copy_from_slice(&length.to_le_bytes());

    assert!(decode_init_command_response(ack).is_err());
}

#[test]
fn init_command_response_decoder_does_not_format_large_wrong_payloads() {
    let packet = ptp_core::encode(&ptp_core::PtpIpPacket::Data(ptp_core::DataBlock {
        transaction_id: 1,
        payload: vec![0xab; 4 * 1024 * 1024],
    }))
    .unwrap();

    let error = decode_init_command_response(packet).unwrap_err();
    assert_eq!(
        error.to_string(),
        "expected InitCommandAck or InitFail, got Data"
    );
}

fn ptp_steps(plan: &ModeEntryPlan) -> &[EntryStep] {
    match &plan.execution {
        ModeEntryExecution::Ptp { steps } => steps,
        other => panic!("expected PTP mode entry, got {other:?}"),
    }
}

fn assert_bootstrap_tail_surfaces(steps: &[EntryStep]) {
    assert_no_gate_metadata_surfaces(steps);
    let d22b = steps
        .iter()
        .position(|st| matches!(st, EntryStep::GetProp { prop: 0xd22b, .. }))
        .expect("D22B bootstrap read crosses FFI");
    let page = steps
        .iter()
        .position(|st| matches!(st, EntryStep::SendOp { op: 0x9053, .. }))
        .expect("0x9053 page op crosses FFI");
    let final_d212 = steps
        .iter()
        .enumerate()
        .skip(page + 1)
        .find_map(|(i, st)| matches!(st, EntryStep::GetProp { prop: 0xd212, .. }).then_some(i))
        .expect("final D212 read crosses FFI after 0x9053");
    assert!(d22b < page && page < final_d212);
    match &steps[page] {
        EntryStep::SendOp { params, .. } => {
            assert!(matches!(
                params.as_slice(),
                [
                    EntryParam::Literal { value: 0 },
                    EntryParam::Literal { value: 0x7530 }
                ]
            ));
        }
        other => panic!("expected 0x9053 SendOp, got {other:?}"),
    }
}

fn assert_no_gate_metadata_surfaces(steps: &[EntryStep]) {
    for step in steps {
        match step {
            EntryStep::SetProp {
                prop: _,
                value: _,
                tolerant: _,
                timeout_ms: _,
            }
            | EntryStep::SetPropRuntime {
                prop: _,
                slot: _,
                if_missing: _,
                tolerant: _,
                timeout_ms: _,
            }
            | EntryStep::GetProp {
                prop: _,
                captures: _,
                tolerant: _,
                timeout_ms: _,
            }
            | EntryStep::ReadEcho {
                prop: _,
                captures: _,
                tolerant: _,
                timeout_ms: _,
            }
            | EntryStep::SendOp {
                op: _,
                params: _,
                captures: _,
                repeat: _,
                tolerant: _,
                timeout_ms: _,
            }
            | EntryStep::OpenChannel {
                role: _,
                tolerant: _,
            }
            | EntryStep::ReopenSession { tolerant: _ }
            | EntryStep::CloseSession {
                transport_close: _,
                tolerant: _,
            } => {}
            EntryStep::AwaitUntil {
                source: _,
                until: _,
                on_each,
                timeout_ms: _,
                interval_ms: _,
                tolerant: _,
                captures: _,
            } => assert_no_gate_metadata_surfaces(on_each),
            EntryStep::Retry { steps, .. } => assert_no_gate_metadata_surfaces(steps),
            EntryStep::Loop { kind, tolerant: _ } => match kind {
                FfiLoopKind::ForEach {
                    collection: _,
                    bind: _,
                    body,
                }
                | FfiLoopKind::Chunk {
                    total: _,
                    size: _,
                    offset_bind: _,
                    length_bind: _,
                    body,
                } => assert_no_gate_metadata_surfaces(body),
            },
            EntryStep::If {
                slot: _,
                equals: _,
                then_steps,
                tolerant: _,
            } => assert_no_gate_metadata_surfaces(then_steps),
            EntryStep::IfElse {
                then_steps,
                else_steps,
                ..
            } => {
                assert_no_gate_metadata_surfaces(then_steps);
                assert_no_gate_metadata_surfaces(else_steps);
            }
        }
    }
}

#[test]
fn platform_filters_supported_connections() {
    let s = store();
    let mac = s.connections(Platform::Macos);
    let ios = s.connections(Platform::Ios);
    let android = s.connections(Platform::Android);
    let linux = s.connections(Platform::Linux);
    assert!(ids(&mac).contains(&"usb"));
    assert!(ids(&mac).contains(&"usb-passthrough"));
    assert!(!ids(&ios).contains(&"usb"));
    assert!(ids(&ios).contains(&"usb-passthrough"));
    assert!(ids(&android).contains(&"usb"));
    assert!(!ids(&android).contains(&"usb-passthrough"));
    assert!(ids(&linux).contains(&"usb"));
    assert!(!ids(&linux).contains(&"usb-passthrough"));
    assert!(ids(&mac).contains(&"app"));
    assert!(ids(&ios).contains(&"app"));
    assert!(ids(&mac).contains(&"wireless-tether"));
    assert!(ids(&mac).contains(&"xlv"));
}

#[test]
fn session_ownership_and_event_delivery_cross_the_ffi_seam() {
    let store = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  usbTether:
    kind: usb
    establishment: usb-claim-session
    session: { ownership: daemonAttached }
    events: { delivery: bestEffort }
  plain:
    kind: wifi
"#
        .into(),
        None,
    )
    .expect("synthetic trait manifest loads");

    let infos = store.connections(Platform::Linux);
    let usb = infos
        .iter()
        .find(|c| c.id == "usbTether")
        .expect("usbTether listed");
    assert!(matches!(
        usb.session_ownership,
        Some(FfiSessionOwnership::DaemonAttached)
    ));
    assert!(matches!(
        usb.event_delivery,
        Some(FfiEventDelivery::BestEffort)
    ));

    // Undeclared trait fields surface as `None`; the consumer falls back.
    let plain = infos
        .iter()
        .find(|c| c.id == "plain")
        .expect("plain listed");
    assert!(plain.session_ownership.is_none());
    assert!(plain.event_delivery.is_none());
}

#[test]
fn operation_gating_is_connection_and_mode_keyed() {
    let s = store();
    // 0x9018 (tether live-view) is available over the tether, wrong-connection over app.
    assert!(matches!(
        s.operation_available(
            "wireless-tether".into(),
            "shooting/stills".into(),
            0x9018,
            vec![]
        ),
        Availability::Available
    ));
    assert!(matches!(
        s.operation_available("app".into(), "shooting/stills".into(), 0x9018, vec![]),
        Availability::WrongConnection
    ));
    for op in [0x101cu16, 0x1018] {
        assert!(matches!(
            s.operation_available(
                "wireless-tether".into(),
                "shooting/stills".into(),
                op,
                vec![]
            ),
            Availability::Available
        ));
    }
    assert!(matches!(
        s.operation_available(
            "wireless-tether".into(),
            "shooting/stills".into(),
            0x1007,
            vec![]
        ),
        Availability::Available
    ));
}

#[test]
fn control_mechanism_varies_by_connection() {
    let s = store();
    let ctl = s
        .control_for("wireless-tether".into(), "shooting/stills".into(), 0x5007)
        .expect("aperture control over tether");
    assert_eq!(ctl.set_method.as_deref(), Some("absolute"));
    assert_eq!(ctl.operation, Some(0x1016));

    let app_aperture = s
        .control_for("app".into(), "shooting/stills".into(), 0x5007)
        .expect("aperture control over app");
    assert_eq!(app_aperture.set_method.as_deref(), Some("vendorStep"));
    assert_eq!(app_aperture.operation, Some(0x902d));
    assert_eq!(app_aperture.readback, Some(0xd212));

    let app_iso = s
        .control_for("app".into(), "shooting/stills".into(), 0xd02a)
        .expect("ISO control over app");
    assert_eq!(app_iso.set_method.as_deref(), Some("absolute"));
    assert_eq!(app_iso.operation, Some(0x1016));
    assert_eq!(app_iso.readback, Some(0xd212));
}

#[test]
fn app_current_behavior_ops_gate_through_ffi() {
    let s = store();
    assert!(matches!(
        s.operation_available("app".into(), "shooting/stills".into(), 0x9026, vec![]),
        Availability::Available
    ));
    assert!(matches!(
        s.operation_available("app".into(), "shooting/stills".into(), 0x100e, vec![]),
        Availability::Available
    ));
    assert!(matches!(
        s.operation_available("app".into(), "image-transfer".into(), 0x1008, vec![]),
        Availability::Available
    ));
    assert!(matches!(
        s.operation_available("app".into(), "image-transfer".into(), 0x101b, vec![]),
        Availability::Available
    ));
}

#[test]
fn mode_entry_returns_the_ground_truth_wire_steps() {
    let s = store();
    let plan = s
        .mode_entry("app".into(), None, "shooting/stills".into())
        .expect("live-view entry");
    let steps = ptp_steps(&plan);
    assert_eq!(steps.len(), 7);
    assert!(matches!(
        &steps[0],
        EntryStep::SetProp {
            prop: 0xdf00,
            value: 6,
            tolerant: true,
            timeout_ms: None,
        }
    ));
    assert!(matches!(
        &steps[1],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 0x16,
            ..
        }
    ));
    assert!(matches!(
        &steps[2],
        EntryStep::ReadEcho { prop: 0xdf2a, .. }
    ));
    assert!(matches!(
        &steps[3],
        EntryStep::SendOp {
            op: 0x902b,
            repeat: 4,
            ..
        }
    ));
    assert!(matches!(
        &steps[4],
        EntryStep::SendOp {
            op: 0x101c,
            params,
            ..
        } if matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0 },
                EntryParam::Literal { value: 0 }
            ]
        )
    ));
    assert!(matches!(
        &steps[5..],
        [
            EntryStep::OpenChannel {
                role: SocketRole::Event,
                ..
            },
            EntryStep::OpenChannel {
                role: SocketRole::LiveView,
                ..
            }
        ]
    ));
}

#[test]
fn restored_gfx100ii_properties_surface_through_ffi() {
    let properties = store().properties();
    for (code, name) in [
        (0x5005, "whiteBalance"),
        (0x500a, "focusMode"),
        (0x500c, "flashMode"),
        (0x5012, "selfTimer"),
        (0xd001, "filmSimulation"),
    ] {
        assert!(properties
            .iter()
            .any(|property| property.code == code && property.name == name));
    }
}

#[test]
fn malformed_predicate_prop_is_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  app:
    kind: ptpip-app
    entries:
      - to: shooting
        steps:
          - awaitUntil:
              source: { poll: "0xd209" }
              until: { prop: "0xzz", eq: 1 }
              timeoutMs: 1000
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("malformed awaitUntil predicate must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Contract(message)
            if message.contains("predicate leaf prop `0xzz` is not a hex property code")
    ));
}

#[test]
fn mode_entry_requires_crosses_the_mirror() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  app:
    kind: ptpip-app
    entries:
      - to: shooting
        steps: []
        requires: { prop: "0xd209", mask: 255, eq: 1 }
"#;
    let store = ConfigStore::from_bundle(body.into(), None).expect("manifest loads");
    let plan = store
        .mode_entry("app".into(), None, "shooting".into())
        .expect("mode entry");
    assert!(matches!(
        plan.requires,
        Some(FfiPredicate::Leaf {
            prop: 0xd209,
            mask: Some(255),
            eq: Some(1),
            ..
        })
    ));
}

#[test]
fn connection_transition_requires_crosses_the_mirror() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  ble:
    kind: ble
    enables:
      - to: app
        mechanism: test
        requires: { prop: "0xd212", ne: 0 }
  app: { kind: ptpip-app, establishment: test }
"#;
    let store = ConfigStore::from_bundle(body.into(), None).expect("manifest loads");
    let transition = store
        .connection_transition("ble".into(), "app".into(), None)
        .expect("connection transition");
    assert!(matches!(
        transition.requires,
        Some(FfiPredicate::Leaf {
            prop: 0xd212,
            ne: Some(0),
            ..
        })
    ));
}

#[test]
fn malformed_requires_predicate_is_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  ble:
    kind: ble
    enables:
      - to: app
        mechanism: test
        requires: { prop: "0xzz", eq: 1 }
  app: { kind: ptpip-app, establishment: test }
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("malformed requires predicate must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Contract(message)
            if message.contains("predicate leaf prop `0xzz` is not a hex property code")
    ));
}

#[test]
fn non_scalar_fixed_value_is_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
values:
  invalid:
    type: fixed
    value: [1, 2]
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("non-scalar fixed value must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Contract(message)
            if message.contains("values.invalid: fixed value is not a scalar")
    ));
}

#[test]
fn string_descriptor_integer_values_are_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0xd001":
    name: example
    type: str
    descriptor: { form: enum, values: [1, 2] }
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("integer values for a string descriptor must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Parse(message)
            if message.contains(
                "properties.0xd001.descriptor.values contains an integer value but property 0xd001 has type str; string enum values must be quoted in YAML"
            )
    ));
}

#[test]
fn non_hex_property_key_is_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties: { "0xzz": { name: bogus } }
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("non-hex property key must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Parse(message)
            if message.contains("properties map key '0xzz' is not a hex property code")
    ));
}

#[test]
fn non_hex_operation_key_is_a_load_error() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
operations: { "0xzz": { name: bogus } }
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("non-hex operation key must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Parse(message)
            if message.contains("operations map key '0xzz' is not a hex operation code")
    ));
}

#[test]
fn connection_establishment_is_returned_as_data() {
    let s = store();
    // wireless-tether: PCSS knock params surfaced for the app to drive.
    let wt = s
        .connection_establishment("wireless-tether".into())
        .unwrap();
    assert_eq!(wt.mechanism.as_deref(), Some("pcss-knock"));
    assert!(wt
        .params
        .iter()
        .any(|kv| kv.key == "knockPort" && kv.value == "51562"));
    assert!(wt
        .params
        .iter()
        .any(|kv| kv.key == "initRetriesMax" && kv.value == "3"));
    assert_eq!(
        wt.activities
            .iter()
            .map(|activity| (activity.id.as_str(), activity.title.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (
                "camera.network.discover",
                Some("Looking for the camera on the network")
            ),
            (
                "camera.network.callback",
                Some("Camera answered, verifying identity")
            ),
            ("camera.session.init", Some("Negotiating with the camera")),
            ("camera.session.open.direct", Some("Opening camera session")),
        ]
    );
    for (activity, checkpoint) in
        wt.activities[..3]
            .iter()
            .zip(["pcssDiscovery", "pcssCallback", "pcssInitHandshake"])
    {
        assert!(matches!(
            &activity.binding,
            ConnectionActivityBinding::HostCheckpoint { name } if name == checkpoint
        ));
    }
    assert!(matches!(
        wt.activities.last(),
        Some(ConnectionActivityDescriptor {
            id,
            version: 2,
            display_role: ConnectionActivityDisplayRole::OpeningSession,
            optional: false,
            binding: ConnectionActivityBinding::HostEstablishment {
                action: HostEstablishment::RetainedSessionOpen {
                    socket_role: SocketRole::Command,
                },
            },
            ..
        }) if id == "camera.session.open.direct"
    ));
    // app is brought up via the BLE→WiFi handover.
    let app = s.connection_establishment("app".into()).unwrap();
    assert_eq!(app.mechanism.as_deref(), Some("ble-establish-wifi-ap"));
    assert_eq!(app.activities.len(), 3);
}

#[test]
fn pcss_rendezvous_is_typed_and_codecs_are_manifest_driven() {
    let s = store();
    let connection = s
        .connections(Platform::Macos)
        .into_iter()
        .find(|candidate| candidate.id == "wireless-tether")
        .expect("wireless-tether connection info");
    assert!(connection.auto_discoverable);
    let rendezvous = s
        .pcss_rendezvous("wireless-tether".into())
        .expect("wireless-tether PCSS rendezvous");
    assert_eq!(rendezvous.callback_port, 51560);
    assert_eq!(rendezvous.knock_port, 51562);
    assert_eq!(rendezvous.protocol, "PCSS/1.0");
    assert_eq!(rendezvous.camera_name.as_deref(), Some("GFX100 II"));
    assert_eq!(
        rendezvous.default_discovery_target,
        PcssDiscoveryTarget::SubnetBroadcast
    );
    assert_eq!(
        rendezvous.supported_discovery_targets,
        [
            PcssDiscoveryTarget::SubnetBroadcast,
            PcssDiscoveryTarget::ExplicitUnicast,
        ]
    );
    assert!(rendezvous.recover_endpoint_by_unicast);
    assert_eq!(
        rendezvous.callback_message_terminator,
        b"SERVICE: PCSS/1.0\r\n"
    );
    assert_eq!(rendezvous.retry_interval_ms, 1_000);
    assert_eq!(rendezvous.max_attempts, 15);
    assert_eq!(rendezvous.connect_timeout_ms, 5_000);
    assert_eq!(rendezvous.init_retries_max, 3);
    assert_eq!(rendezvous.init_retries_backoff_ms, 500);
    assert_eq!(rendezvous.init_retry_reasons, [0x2019]);
    let retry = s
        .connection_init_retry_policy("wireless-tether".into())
        .expect("typed PCSS init retry policy");
    assert_eq!(retry.max_retries, 3);
    assert_eq!(retry.backoff_ms, 500);
    assert_eq!(retry.when_reasons, vec![0x2019]);

    let discovery = s
        .build_pcss_discovery("wireless-tether".into(), "192.0.2.49".into())
        .expect("discovery builds");
    assert_eq!(
        discovery,
        b"DISCOVERY * HTTP/1.1\r\nHOST: 192.0.2.49\r\nMX: 5\r\nSERVICE: PCSS/1.0\r\n\0"
    );
    let guid = vec![
        0xf2, 0xe4, 0x53, 0x8f, 0xad, 0xa5, 0x48, 0x5d, 0x87, 0xb2, 0x7f, 0x0b, 0xd3, 0xd5, 0xde,
        0xd0,
    ];
    let init = s
        .build_pcss_init(
            "wireless-tether".into(),
            guid,
            "192.0.2.49".into(),
            "mbp".into(),
        )
        .expect("PCSS init builds");
    assert_eq!(init.len(), 82);
    assert_eq!(&init[0..8], &[82, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(&init[24..28], &[0x31, 0x02, 0x00, 0xc0]);
    assert_eq!(&init[28..36], &[b'm', 0, b'b', 0, b'p', 0, 0, 0]);
    assert!(s
        .build_pcss_init(
            "wireless-tether".into(),
            vec![0; 15],
            "192.0.2.49".into(),
            "mbp".into(),
        )
        .is_err());
    assert!(s
        .build_pcss_init(
            "wireless-tether".into(),
            vec![0; 16],
            "192.0.2.49".into(),
            "mbp\0other".into(),
        )
        .is_err());
    assert!(s
        .build_pcss_init(
            "wireless-tether".into(),
            vec![0; 16],
            "not-ipv4".into(),
            "mbp".into(),
        )
        .is_err());
    assert!(s
        .build_pcss_init(
            "wireless-tether".into(),
            vec![0; 16],
            "192.0.2.49".into(),
            "thirteen-units".into(),
        )
        .is_err());
    let notify = s
        .parse_pcss_notify(
            "wireless-tether".into(),
            b"NOTIFY * HTTP/1.1\r\nDSC: 198.51.100.50\r\nCAMERANAME: CAMERA\r\nDSCPORT: 15740\r\nMX: 7\r\nSERVICE: PCSS/1.0\r\n"
                .to_vec(),
        )
        .expect("notify parses");
    assert_eq!(notify.camera_ipv4, "198.51.100.50");
    assert_eq!(notify.camera_name, "CAMERA");
    assert_eq!(notify.command_port, 15740);
    assert_eq!(notify.service, "PCSS/1.0");
    assert_eq!(
        s.build_pcss_callback_ack("wireless-tether".into())
            .expect("ack builds"),
        b"HTTP/1.1 200 OK\r\n\0"
    );
    assert!(s
        .build_pcss_discovery("wireless-tether".into(), "not-ipv4".into())
        .is_err());
    assert!(s.pcss_rendezvous("app".into()).is_none());

    let manifest_without_camera_name =
        data("fuji/gfx100ii/gfx100ii.yaml").replace("      cameraName: \"GFX100 II\"\n", "");
    let without_camera_name =
        ConfigStore::from_bundle(manifest_without_camera_name, Some(data("fuji/fuji.yaml")))
            .expect("fixture without PCSS cameraName loads");
    assert_eq!(
        without_camera_name
            .pcss_rendezvous("wireless-tether".into())
            .expect("fixture has PCSS rendezvous")
            .camera_name,
        None
    );

    let unicast_only_manifest = data("fuji/gfx100ii/gfx100ii.yaml").replace(
        "        default: subnetBroadcast\n        supported: [subnetBroadcast, explicitUnicast]",
        "        default: explicitUnicast\n        supported: [explicitUnicast]",
    );
    let unicast_only =
        ConfigStore::from_bundle(unicast_only_manifest, Some(data("fuji/fuji.yaml")))
            .expect("explicitUnicast-only body with endpoint recovery loads");
    let unicast_rendezvous = unicast_only
        .pcss_rendezvous("wireless-tether".into())
        .expect("explicitUnicast-only PCSS rendezvous");
    assert_eq!(
        unicast_rendezvous.default_discovery_target,
        PcssDiscoveryTarget::ExplicitUnicast
    );
    assert_eq!(
        unicast_rendezvous.supported_discovery_targets,
        [PcssDiscoveryTarget::ExplicitUnicast]
    );
    assert!(unicast_rendezvous.recover_endpoint_by_unicast);
}

#[test]
fn pcss_retry_queries_preserve_full_u32_init_fail_reasons() {
    let manifest = data("fuji/gfx100ii/gfx100ii.yaml")
        .replace("whenReasons: [\"0x2019\"]", "whenReasons: [\"0x00012019\"]");
    let s = ConfigStore::from_bundle(manifest, Some(data("fuji/fuji.yaml")))
        .expect("bundle accepts a full-width InitFail reason");

    let rendezvous = s
        .pcss_rendezvous("wireless-tether".into())
        .expect("wireless-tether PCSS rendezvous");
    assert_eq!(rendezvous.init_retry_reasons, [0x0001_2019]);

    let retry = s
        .connection_init_retry_policy("wireless-tether".into())
        .expect("typed PCSS init retry policy");
    assert_eq!(retry.when_reasons, [0x0001_2019]);
}

#[test]
fn pcss_transfer_and_semantic_controls_surface_evidence_state() {
    let s = store();
    let transfer = s
        .object_transfer_contract("wireless-tether".into())
        .expect("PCSS object-transfer contract");
    assert!(matches!(
        transfer.strategy,
        ObjectTransferStrategy::WholeObject
    ));
    assert!(matches!(
        transfer.resume_policy,
        ObjectTransferResumePolicy::RestartFromZero
    ));
    assert!(matches!(transfer.read_action, ActionVerb::GetObject));
    assert!(matches!(
        transfer.completion_action,
        Some(ActionVerb::DeleteObject)
    ));
    assert!(matches!(
        transfer.completion_after,
        Some(ObjectTransferCompletionTiming::LocalCommit)
    ));
    assert_eq!(transfer.formats.len(), 5);
    for confirmed_code in [0x3801_u16, 0x3812, 0xb103, 0xb105] {
        assert!(
            transfer.formats.iter().any(|format| {
                format.code == confirmed_code
                    && matches!(format.support, ObjectTransferFormatSupport::Confirmed)
            }),
            "expected format 0x{confirmed_code:04x} confirmed on wireless-tether"
        );
    }
    assert!(transfer.formats.iter().any(|format| {
        format.code == 0x300d && matches!(format.support, ObjectTransferFormatSupport::Experimental)
    }));

    let controls = s.control_surface("wireless-tether".into(), "shooting/stills".into());
    assert_eq!(controls.len(), 5);
    let focus = controls
        .iter()
        .find(|control| matches!(control.role, ControlRole::FocusArea))
        .expect("focus-area semantic control");
    assert_eq!(focus.property, 0xd395);
    let exposure_bias = controls
        .iter()
        .find(|control| matches!(control.role, ControlRole::ExposureBias))
        .expect("exposure-bias semantic control");
    assert_eq!(exposure_bias.property, 0x5010);
    assert!(matches!(
        exposure_bias.read_source,
        ControlReadSource::DirectProperty
    ));
    assert!(matches!(
        exposure_bias.evidence_basis,
        ControlEvidenceBasis::WriteProbe
    ));
    assert!(matches!(
        exposure_bias.observed_effect,
        ControlObservedEffect::Confirmed
    ));
    assert_eq!(exposure_bias.control.operation, Some(0x1016));
}

#[test]
fn value_policy_resolves_initiator_identity_from_manufacturer_tier() {
    let s = store();
    match s.value("initiatorGuid".into()) {
        Some(ResolvedValue::Fixed { value }) => {
            assert_eq!(value, "f2e4538fada5485d87b27f0bd3d5ded0");
        }
        other => panic!("expected fixed initiator GUID, got {other:?}"),
    }
}

#[test]
fn explained_gate_traces_real_data_decisions() {
    let s = store();
    let wrong_connection =
        s.operation_available_explained("app".into(), "shooting/stills".into(), 0x9018, vec![]);
    assert!(matches!(
        wrong_connection.availability,
        Availability::WrongConnection
    ));
    assert!(!wrong_connection.trace.connection_ok);
    assert!(wrong_connection.trace.requires.is_none());
    assert!(wrong_connection.trace.reason.contains("wireless-tether"));

    let available = s.operation_available_explained(
        "wireless-tether".into(),
        "shooting/stills".into(),
        0x9018,
        vec![],
    );
    assert!(matches!(available.availability, Availability::Available));
    assert!(available.trace.connection_ok && available.trace.mode_ok);

    let unknown =
        s.operation_available_explained("app".into(), "shooting/stills".into(), 0x9999, vec![]);
    assert!(matches!(unknown.availability, Availability::Unavailable));
    assert!(unknown.trace.reason.contains("not defined"));
}

#[test]
fn explained_gate_carries_predicate_leaf_detail_through_ffi() {
    // Synthetic manifest (FFI plumbing test, NOT camera facts): an op with a
    // `requires` prerequisite so the leaf-eval detail flows through the boundary.
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: FUJIFILM, model: GFX100 II, firmware: "2.30" }
operations:
  "0x101c": { name: OpenCap, modes: [shooting], connections: [app], requires: { prop: "0xd212", mask: 0x00ff, ne: 0 } }
connections: { app: { kind: ptpip-app } }
modes: { "shooting/stills": {} }
"#;
    let s = ConfigStore::from_bundle(yaml.to_string(), None).expect("loads");
    // Low byte masks to 0 → `ne 0` fails → Blocked, and the leaf shows exactly why.
    let g = s.operation_available_explained(
        "app".into(),
        "shooting/stills".into(),
        0x101c,
        vec![PropObservation {
            code: 0xd212,
            value: 0xab00,
        }],
    );
    assert!(matches!(g.availability, Availability::Blocked));
    let req = g.trace.requires.expect("requires evaluated");
    assert!(!req.passed);
    let leaf = &req.leaves[0];
    assert_eq!(leaf.prop, "0xd212");
    assert_eq!(leaf.observed, Some(0xab00));
    assert_eq!(leaf.effective, Some(0x00));
    assert!(!leaf.passed);
    // Satisfy it → Available.
    let ok = s.operation_available_explained(
        "app".into(),
        "shooting/stills".into(),
        0x101c,
        vec![PropObservation {
            code: 0xd212,
            value: 0xab01,
        }],
    );
    assert!(matches!(ok.availability, Availability::Available));
    assert!(ok.trace.requires.unwrap().passed);
}

#[test]
fn property_value_width_resolves_from_manifest_type() {
    let s = store();
    // Scalar manifest types map to encoder widths; u8a (rawSettings) and unknown props → None.
    assert!(matches!(
        s.property_value_width(0xd246),
        Some(ValueWidth::U8)
    )); // stills/video selector u8
    assert_eq!(
        encode_value(1, ValueWidth::U8).expect("u8 encodes across the FFI seam"),
        vec![0x01]
    );
    assert!(matches!(
        s.property_value_width(0x5007),
        Some(ValueWidth::U16)
    )); // aperture u16
    assert!(matches!(
        s.property_value_width(0xdf28),
        Some(ValueWidth::U32)
    )); // featureVersion u32
    assert!(matches!(
        s.property_value_width(0xd02a),
        Some(ValueWidth::U32)
    )); // App still ISO u32 — literal/auto, degenerate u16 stub overridden (#100)
    assert!(matches!(
        s.property_value_width(0xd240),
        Some(ValueWidth::U32)
    )); // shutter u32 — 0x80000000|denom*1000, stub overridden (#100)
    assert!(matches!(
        s.property_value_width(0x5010),
        Some(ValueWidth::I16)
    )); // exposure bias i16 — signed (#88)
    assert!(matches!(
        s.property_value_width(0x500f),
        Some(ValueWidth::I32)
    )); // standard ISO (ExposureIndex) i32 — signed, auto sentinels (#88)
    assert!(matches!(
        s.property_value_width(0xd226),
        Some(ValueWidth::U16)
    )); // imageImportFilter u16
    assert!(matches!(
        s.property_value_width(0xd227),
        Some(ValueWidth::U16)
    )); // imageImportSort u16
    assert!(s.property_value_width(0xd185).is_none()); // rawSettings u8a → unsupported
    assert!(s.property_value_width(0x9999).is_none()); // unknown property
}

#[test]
fn property_value_codec_crosses_the_ffi_seam() {
    let s = consolidated_store();
    let decoded = s
        .decode_property(0xd02a, 0x8000_1900)
        .expect("auto ISO decodes through the manifest");
    assert_eq!(decoded.raw, 0x8000_1900);
    assert_eq!(decoded.label, "AUTO 6400");
    assert_eq!(
        s.encode_property(0xd02a, "AUTO 6400".into())
            .expect("auto ISO encodes"),
        vec![0x00, 0x19, 0x00, 0x80]
    );

    let iso = s
        .properties()
        .into_iter()
        .find(|p| p.code == 0xd02a)
        .expect("still ISO in catalog");
    assert!(iso.value_rows.iter().any(|row| row.label == "6400"));
    let sentinel = iso
        .value_encoding
        .as_ref()
        .and_then(|enc| enc.sentinel.as_ref())
        .expect("sentinel metadata crosses the seam");
    assert_eq!(sentinel.mask, 0x8000_0000);
    assert_eq!(sentinel.meaning.as_deref(), Some("autoCeiling"));
    assert_eq!(sentinel.label_prefix, "AUTO");
    let encoding = iso
        .value_encoding
        .expect("encoding metadata crosses the seam");
    assert!(
        encoding.masks.iter().any(|mask| mask.mask == 0x4000_0000
            && mask.meaning.as_deref() == Some("extendedSensitivity")),
        "extended-sensitivity mask must cross the FFI seam"
    );
    assert!(matches!(
        encoding.decoder,
        Some(PropertyValueDecoderInfo::Integer {
            min: Some(40),
            max: Some(102400)
        })
    ));
    let profile = iso
        .value_profiles
        .iter()
        .find(|profile| profile.connection.as_deref() == Some("app"))
        .expect("still ISO app value profile crosses the seam");
    assert!(profile.rows.iter().any(|row| row.raw == 80 && row.legal));
    assert!(profile
        .rows
        .iter()
        .any(|row| row.raw == 50 && !row.legal && row.write_store_raw == Some(80)));

    let aperture = s
        .properties()
        .into_iter()
        .find(|p| p.code == 0x5007)
        .expect("aperture in catalog");
    assert!(matches!(
        aperture
            .value_encoding
            .and_then(|encoding| encoding.decoder),
        Some(PropertyValueDecoderInfo::FNumber { scale: 100 })
    ));

    let shutter = s
        .properties()
        .into_iter()
        .find(|p| p.code == 0xd240)
        .expect("extended shutter in catalog");
    assert!(matches!(
        shutter.value_encoding.and_then(|encoding| encoding.decoder),
        Some(PropertyValueDecoderInfo::ShutterSpeed {
            fraction_mask: 0x8000_0000,
            scale: 1000
        })
    ));
    assert!(
        shutter.dispositions.iter().any(|d| {
            d.disposition == PropertyDispositionKind::DescriptorEmptyPayload
                && d.response_code.is_none()
                && d.connections == ["app"]
        }),
        "0xd240 must surface DescriptorEmptyPayload on app across FFI"
    );

    let s1_lock_color = s
        .properties()
        .into_iter()
        .find(|p| p.code == 0xd209)
        .expect("s1LockColor in catalog");
    assert!(
        s1_lock_color.dispositions.iter().any(|d| {
            d.disposition == PropertyDispositionKind::DescriptorEmptyPayload
                && d.response_code.is_none()
                && d.connections == ["app"]
        }),
        "0xd209 must surface DescriptorEmptyPayload on app across FFI"
    );
    let app_d209_profile = s1_lock_color
        .value_profiles
        .iter()
        .find(|profile| profile.connection.as_deref() == Some("app"))
        .expect("0xd209 app value profile crosses the seam");
    assert_eq!(app_d209_profile.mode.as_deref(), Some("shooting"));
    assert_eq!(
        app_d209_profile
            .rows
            .iter()
            .map(|row| (row.raw, row.label.as_str()))
            .collect::<Vec<_>>(),
        [(0, "idle"), (1, "success"), (2, "failure")]
    );
}

#[test]
fn algorithmic_value_decode_crosses_the_ffi_seam() {
    let s = store();
    assert_eq!(s.value_label(0xd02a, 0x4000_0028), None);
    assert_eq!(s.value_label(0x5007, 360), None);
    for (prop, raw, expected) in [
        (0xd02a, 0x4000_0028, "EXT 40"),
        (0xd02a, 0x8000_00c8, "AUTO 200"),
        (0xd240, 0x8000_0000 | 250_000, "1/250"),
        (0xd240, 2_500, "2.5\""),
        (0x5007, 170, "F1.7"),
        (0x5007, 200, "F2.0"),
        (0x5007, 360, "F3.6"),
        (0x5007, 1000, "F10"),
    ] {
        let decoded = s
            .decode_property(prop, raw)
            .unwrap_or_else(|| panic!("0x{prop:04x} raw 0x{raw:08x} decodes"));
        assert_eq!(decoded.label, expected);
        assert_eq!(decoded.raw, raw);
    }
    assert!(s.decode_property(0x5007, 0).is_none());

    assert_eq!(
        s.decode_property(0xd02a, 0x4000_6400)
            .expect("authored EXT row decodes")
            .label,
        "25600"
    );
}

#[test]
fn algorithmic_fnumber_encode_crosses_the_ffi_seam() {
    for s in [store(), consolidated_store()] {
        assert_eq!(
            s.encode_property(0x5007, "F3.6".into())
                .expect("unlisted f-number encodes"),
            360_u16.to_le_bytes().to_vec()
        );
        for (raw, label) in [
            (95_u16, "F0.95"),
            (200_u16, "F2.0"),
            (360_u16, "F3.6"),
            (1000_u16, "F10"),
            (1050_u16, "F10.5"),
            (1200_u16, "F12"),
            (4500_u16, "F45"),
        ] {
            let decoded = s
                .decode_property(0x5007, i64::from(raw))
                .unwrap_or_else(|| panic!("0x5007 raw {raw} decodes"));
            assert_eq!(decoded.label, label);
            assert_eq!(
                s.encode_property(0x5007, decoded.label)
                    .unwrap_or_else(|e| panic!("0x5007 label {label} encodes: {e}")),
                raw.to_le_bytes().to_vec()
            );
        }
        for invalid in ["F0", "F-2.8", "F3.655", "f3.6", "F700", "AUTO"] {
            assert!(
                s.encode_property(0x5007, invalid.into()).is_err(),
                "0x5007 must reject {invalid:?}"
            );
        }
    }
}

#[test]
fn property_sentinel_codec_does_not_require_legacy_label_rows() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Body, firmware: "1.0" }
properties:
  "0xd02a":
    name: stillIso
    type: u32
    access: readWrite
    valueRows:
      - { label: "6400", raw: 6400 }
    valueEncoding:
      sentinel: { mask: 2147483648, meaning: autoCeiling, labelPrefix: AUTO }
"#;
    let s = ConfigStore::from_bundle(yaml.to_string(), None).expect("bundle loads");
    assert_eq!(
        s.decode_property(0xd02a, 0x8000_1900)
            .expect("sentinel decode")
            .label,
        "AUTO 6400"
    );
    assert_eq!(
        s.encode_property(0xd02a, "AUTO 6400".into())
            .expect("sentinel encode"),
        vec![0x00, 0x19, 0x00, 0x80]
    );
}

#[test]
fn property_payload_surfaces_d212_record_stream() {
    let s = store();
    // 0xD212 live-status is a record stream the app walks; the descriptor + its
    // member allowlist must survive the FFI boundary intact (a dropped `members`
    // would silently lose the poll set the consumer keys on).
    let p = s
        .property_payload(0xd212)
        .expect("0xD212 carries a payload descriptor");
    assert!(matches!(p.form, PayloadForm::RecordStream));
    assert_eq!(p.count_width, Some(2));
    let rec = p.record.expect("record layout present");
    assert_eq!((rec.code_width, rec.value_width), (2, 4));
    assert!(p.members.iter().any(|member| member.code == 0xd17c)); // s1Lock
    assert!(p.members.iter().any(|member| member.code == 0xd209)); // s1LockColor
    assert!(p.members.iter().any(|member| member.code == 0x5007)); // aperture
    assert_eq!(
        p.members
            .iter()
            .find(|member| member.code == 0x5010)
            .map(|member| member.encoding),
        Some(RecordValueEncodingInfo::SignedZeroExtended {
            width: 4,
            signed_width: 2,
        })
    );
    assert_eq!(
        p.members
            .iter()
            .find(|member| member.code == 0xd22f)
            .map(|member| member.encoding),
        Some(RecordValueEncodingInfo::PtpString)
    );
    assert!(s.property_payload(0x5007).is_none()); // a scalar property → no payload
}

#[test]
fn take_to_get_entry_reestablishes_with_image_import_launch() {
    let s = store();
    let plan = s
        .mode_entry(
            "app".into(),
            Some("shooting/stills".into()),
            "image-transfer".into(),
        )
        .expect("from-Stills image-import entry");
    let ModeEntryExecution::ReestablishConnection {
        connection,
        exit_steps,
        establishment_params,
    } = &plan.execution
    else {
        panic!("expected outer re-establishment, got {:?}", plan.execution);
    };
    assert_eq!(connection, "app");
    assert_eq!(
        establishment_params
            .iter()
            .find(|param| param.key == "launchMode")
            .map(|param| param.value.as_str()),
        Some("3")
    );
    assert!(matches!(
        exit_steps[0],
        EntryStep::SendOp { op: 0x1018, .. }
    ));
    assert!(matches!(
        exit_steps[1],
        EntryStep::CloseSession {
            transport_close: true,
            tolerant: false,
        }
    ));
    assert_eq!(exit_steps.len(), 2);

    let cold = s
        .mode_entry("app".into(), None, "image-transfer".into())
        .expect("cold image-transfer entry");
    assert!(ptp_steps(&cold).iter().all(|step| !matches!(
        step,
        EntryStep::SendOp {
            op: 0x9050 | 0x9053,
            ..
        } | EntryStep::Retry { .. }
    )));
}

#[test]
fn store_rejects_an_unmappable_reestablishment_exit_step() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  app:
    establishment: test
    entries:
      - { to: image-transfer, steps: [] }
      - to: image-transfer
        from: shooting/stills
        reestablishConnection:
          params: { launchMode: "3" }
          exitSteps:
            - { sendOp: not-a-hex-code }
"#;
    let error = match ConfigStore::from_bundle(body.into(), None) {
        Ok(_) => panic!("unmappable exit step must fail store construction"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ConfigError::Contract(message)
            if message.contains("mode entry app[1] exitSteps contains an unmappable step")
    ));
}

#[test]
fn get_to_take_entry_switches_in_session_then_starts_live_view() {
    let s = store();
    let plan = s
        .mode_entry(
            "app".into(),
            Some("image-transfer".into()),
            "shooting/stills".into(),
        )
        .expect("from-image-transfer live-view entry");
    let steps = ptp_steps(&plan);
    assert_eq!(steps.len(), 7);
    assert!(!steps
        .iter()
        .any(|step| matches!(step, EntryStep::ReopenSession { .. })));
    assert!(matches!(
        &steps[0],
        EntryStep::SetProp {
            prop: 0xdf00,
            value: 6,
            tolerant: true,
            timeout_ms: None,
        }
    ));
    assert!(matches!(
        &steps[1],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 0x16,
            ..
        }
    ));
    assert!(matches!(
        &steps[2],
        EntryStep::SetProp {
            prop: 0xdf2a,
            value: 2,
            ..
        }
    ));
    assert!(matches!(
        &steps[3],
        EntryStep::SendOp {
            op: 0x902b,
            repeat: 4,
            ..
        }
    ));
    assert!(matches!(
        &steps[steps.len() - 3..],
        [
            EntryStep::SendOp {
                op: 0x101c,
                params,
                ..
            },
            EntryStep::OpenChannel {
                role: SocketRole::Event,
                ..
            },
            EntryStep::OpenChannel {
                role: SocketRole::LiveView,
                ..
            }
        ] if matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0 },
                EntryParam::Literal { value: 0 }
            ]
        )
    ));
    assert!(
        !steps
            .iter()
            .any(|st| matches!(st, EntryStep::SendOp { op: 0x1018, .. })),
        "Get→Take must not terminate a non-existent live-view stream"
    );
}

#[test]
fn d246_stills_video_edges_surface_through_ffi() {
    let s = store();
    let to_video = s
        .mode_entry(
            "app".into(),
            Some("shooting/stills".into()),
            "shooting/video".into(),
        )
        .expect("stills→video selector");
    let to_video_steps = ptp_steps(&to_video);
    assert_eq!(to_video_steps.len(), 1);
    assert!(matches!(
        to_video_steps[0],
        EntryStep::SetProp {
            prop: 0xd246,
            value: 1,
            tolerant: false,
            timeout_ms: None,
        }
    ));

    let to_stills = s
        .mode_entry(
            "app".into(),
            Some("shooting/video".into()),
            "shooting/stills".into(),
        )
        .expect("video→stills selector");
    let to_stills_steps = ptp_steps(&to_stills);
    assert_eq!(to_stills_steps.len(), 1);
    assert!(matches!(
        to_stills_steps[0],
        EntryStep::SetProp {
            prop: 0xd246,
            value: 0,
            tolerant: false,
            timeout_ms: None,
        }
    ));
}

#[test]
fn read_device_info_action_pairs_with_the_device_info_codec() {
    // The #173 seam: opcode from the manifest action, layout from the FFI
    // codec — the app spells neither.
    let s = store();
    let read = s
        .action("wireless-tether".into(), ActionVerb::ReadDeviceInfo)
        .expect("wireless-tether.actions.readDeviceInfo");
    assert_eq!(read.mode, "", "identity read is not mode-gated");
    assert!(matches!(
        read.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp { op: 0x1001, .. }
    ));
    // NOT authored on `app`: the reference app never sends 0x1001 on the reference app
    // channel (v6 wire-level run: zero 0x1001 frames) — evidence-deferred.
    assert!(s.action("app".into(), ActionVerb::ReadDeviceInfo).is_none());

    // Codec half: a real DeviceInfo dataset round-trips, serial included.
    let di = ptp_core::DeviceInfo {
        standard_version: 100,
        manufacturer: "FUJIFILM".into(),
        model: "GFX100 II".into(),
        device_version: "2.30".into(),
        serial_number: "PTPSIM-GFX100II-0001".into(),
        operations_supported: vec![0x1001, 0x1002],
        ..Default::default()
    };
    let mut w = Writer::new();
    di.encode(&mut w).unwrap();
    let parsed = parse_device_info(w.into_vec()).unwrap();
    assert_eq!(parsed.serial_number, "PTPSIM-GFX100II-0001");
    assert_eq!(parsed.model, "GFX100 II");
    assert_eq!(parsed.operations_supported, vec![0x1001, 0x1002]);
}

#[test]
fn pcss_live_view_verbs_are_exact_and_preserve_connection_specific_shapes() {
    let s = store();
    assert_eq!(
        parse_action_verb("startLiveView".into()),
        Some(ActionVerb::StartLiveView)
    );
    assert_eq!(
        parse_action_verb("pollLiveView".into()),
        Some(ActionVerb::PollLiveView)
    );
    assert_eq!(
        parse_action_verb("stopLiveView".into()),
        Some(ActionVerb::StopLiveView)
    );
    assert_eq!(parse_action_verb("start-live-view".into()), None);
    assert_eq!(parse_action_verb("poll-live-view".into()), None);
    assert_eq!(parse_action_verb("stop-live-view".into()), None);
    assert_eq!(parse_action_verb("StartLiveView".into()), None);
    assert_eq!(parse_action_verb("PollLiveView".into()), None);
    assert_eq!(parse_action_verb("StopLiveView".into()), None);

    let start = s
        .action("wireless-tether".into(), ActionVerb::StartLiveView)
        .expect("wireless-tether.actions.startLiveView");
    assert_eq!(start.mode, "shooting");
    assert!(start.initiator.as_ref().unwrap().params.is_empty());
    assert!(matches!(
        start.initiator.as_ref().unwrap().steps.as_slice(),
        [
            EntryStep::Retry {
                steps: terminate_steps,
                fallback_steps: terminate_fallback_steps,
                when_response_codes: terminate_response_codes,
                when_failure_classes: terminate_failure_classes,
                max_attempts: 10,
                retry_delay_ms: 300,
                tolerant: true,
            },
            EntryStep::SetProp {
                prop: 0xd1bc,
                value: 2,
                tolerant: false,
                timeout_ms: None,
            },
            EntryStep::SendOp {
                op: 0x101c,
                params,
                captures,
                repeat: 1,
                tolerant: false,
                timeout_ms: None,
            }
        ] if terminate_response_codes.as_slice() == [0x2019]
            && terminate_failure_classes.is_empty()
            && terminate_fallback_steps.is_empty()
            && matches!(
                terminate_steps.as_slice(),
                [EntryStep::SendOp {
                    op: 0x1018,
                    params: terminate_params,
                    captures: terminate_captures,
                    repeat: 1,
                    tolerant: false,
                    timeout_ms: None,
                }] if matches!(
                    terminate_params.as_slice(),
                    [EntryParam::Literal { value: 1 }]
                ) && terminate_captures.is_empty()
            )
            && matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0 },
                EntryParam::Literal { value: 0 }
            ]
        ) && captures.is_empty()
    ));

    let poll = s
        .action("wireless-tether".into(), ActionVerb::PollLiveView)
        .expect("wireless-tether.actions.pollLiveView");
    assert_eq!(poll.mode, "shooting");
    assert!(poll.initiator.as_ref().unwrap().params.is_empty());
    assert!(matches!(
        poll.initiator.as_ref().unwrap().steps.as_slice(),
        [EntryStep::Retry {
            steps,
            fallback_steps,
            when_response_codes,
            when_failure_classes,
            max_attempts: 10,
            retry_delay_ms: 100,
            tolerant: false,
        }] if when_response_codes.as_slice() == [0x2002]
            && when_failure_classes.is_empty()
            && fallback_steps.is_empty()
            && matches!(
                steps.as_slice(),
                [EntryStep::SendOp {
                    op: 0x9018,
                    params,
                    captures,
                    repeat: 1,
                    tolerant: false,
                    timeout_ms: None,
                }] if params.is_empty() && captures.is_empty()
            )
    ));

    let stop = s
        .action("wireless-tether".into(), ActionVerb::StopLiveView)
        .expect("wireless-tether.actions.stopLiveView");
    assert_eq!(stop.mode, "shooting");
    assert!(stop.initiator.as_ref().unwrap().params.is_empty());
    assert!(matches!(
        stop.initiator.as_ref().unwrap().steps.as_slice(),
        [EntryStep::SendOp {
            op: 0x1018,
            params,
            captures,
            repeat: 1,
            tolerant: false,
            timeout_ms: None,
        }] if matches!(
            params.as_slice(),
            [EntryParam::Literal { value: 1 }]
        ) && captures.is_empty()
    ));

    let enumerate = s
        .action("wireless-tether".into(), ActionVerb::EnumerateObjects)
        .expect("wireless-tether.actions.enumerateObjects");
    assert_eq!(enumerate.mode, "");
    assert!(matches!(
        enumerate.initiator.as_ref().unwrap().steps.as_slice(),
        [EntryStep::SendOp {
            op: 0x1007,
            params,
            captures,
            repeat: 1,
            tolerant: false,
            timeout_ms: None,
        }] if matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0xffff_ffff },
                EntryParam::Literal { value: 0 },
            ]
        ) && matches!(
            captures.as_slice(),
            [CaptureInfo {
                bind,
                source: CaptureSourceInfo::PtpU32Array,
                ..
            }] if bind == "objectHandles"
        )
    ));

    for verb in [
        ActionVerb::StartLiveView,
        ActionVerb::PollLiveView,
        ActionVerb::StopLiveView,
    ] {
        assert!(s.action("app".into(), verb).is_none());
    }
}

#[test]
fn action_returns_pcss_shutter_with_objects_available_trigger() {
    // wireless-tether shutter — the wire-confirmed 3-beat virtual-shutter
    // (setProp 0xD039 phases + sendOp 0x100E). triggers: [ObjectsAvailable{1,3}]
    // because PCSS exposes 1-3 queued objects depending on user's JPEG/HEIF/RAW.
    let s = store();
    let shutter = s
        .action("wireless-tether".into(), ActionVerb::Shutter)
        .expect("wireless-tether.actions.shutter");
    assert_eq!(shutter.mode, "shooting/stills");
    assert!(shutter.initiator.as_ref().unwrap().params.is_empty());
    assert_eq!(shutter.initiator.as_ref().unwrap().steps.len(), 6); // 3 beats × 2 ops each
                                                                    // Trigger surfaces as a tagged enum with min/max payload.
    assert_eq!(shutter.triggers.len(), 1);
    assert!(
        matches!(
            shutter.triggers[0],
            ActionEffect::ObjectsAvailable { min: 1, max: 3 }
        ),
        "expected ObjectsAvailable{{1,3}}, got {:?}",
        shutter.triggers[0]
    );
}

#[test]
fn action_returns_pcss_keepalive_recipe() {
    let s = store();
    let keepalive = s
        .action("wireless-tether".into(), ActionVerb::Keepalive)
        .expect("wireless-tether.actions.keepalive");
    assert_eq!(keepalive.mode, "");
    assert!(keepalive.initiator.as_ref().unwrap().params.is_empty());
    assert!(keepalive.triggers.is_empty());
    assert_eq!(keepalive.initiator.as_ref().unwrap().steps.len(), 1);
    assert!(matches!(
        keepalive.initiator.as_ref().unwrap().steps[0],
        EntryStep::SetProp {
            prop: 0xd21c,
            value: 0,
            ..
        }
    ));
}

#[test]
fn action_returns_app_shutter_with_postview_event_trigger() {
    // Same verb, different connection — the reference app shutter take cycle (#29):
    // 0x100E → awaitUntil the 0xC001 PostviewComplete event → 0x9022 read.
    let s = store();
    let shutter = s
        .action("app".into(), ActionVerb::Shutter)
        .expect("app.actions.shutter");
    assert_eq!(shutter.initiator.as_ref().unwrap().steps.len(), 3);
    assert!(matches!(
        shutter.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp { op: 0x100e, .. }
    ));
    // The postview await surfaces as an event-source AwaitUntil; a dropped step
    // would silently break the manifest-scripted take cycle.
    assert!(matches!(
        &shutter.initiator.as_ref().unwrap().steps[1],
        EntryStep::AwaitUntil {
            source: FfiAwaitSource::Event {
                code: 0xc001,
                then_poll: None
            },
            ..
        }
    ));
    assert!(matches!(
        shutter.initiator.as_ref().unwrap().steps[2],
        EntryStep::SendOp { op: 0x9022, .. }
    ));
    assert!(matches!(shutter.triggers[0], ActionEffect::PostviewEvent));
}

#[test]
fn action_getobject_params_differ_per_connection_same_verb() {
    // PCSS getObject: whole-object 0x1009 with params: [handle].
    // reference app getObject: chunked 0x101B with params: [handle, offset, length].
    // Consumer reads .params at the call site to know what to bind.
    let s = store();
    let pcss = s
        .action("wireless-tether".into(), ActionVerb::GetObject)
        .expect("wireless-tether.actions.getObject");
    let app = s
        .action("app".into(), ActionVerb::GetObject)
        .expect("app.actions.getObject");
    assert_eq!(
        pcss.initiator.as_ref().unwrap().params,
        vec!["handle".to_string()]
    );
    assert_eq!(
        app.initiator.as_ref().unwrap().params,
        vec![
            "handle".to_string(),
            "offset".to_string(),
            "length".to_string()
        ]
    );
    assert!(matches!(
        pcss.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp {
            op: 0x1009,
            ref params,
            ..
        } if params.len() == 1
    ));
    assert!(matches!(
        app.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp {
            op: 0x101b,
            ref params,
            ..
        } if matches!(
            params.as_slice(),
            [
                EntryParam::Runtime { slot: h, shift: 0, mask: None },
                EntryParam::Runtime { slot: o1, shift: 0, mask: Some(0xffff_ffff) },
                EntryParam::Runtime { slot: l, shift: 0, mask: None },
                EntryParam::Runtime { slot: o2, shift: 32, mask: None },
            ] if h == "handle" && o1 == "offset" && l == "length" && o2 == "offset"
        )
    ));
}

#[test]
fn action_import_objects_surfaces_the_nested_transfer_loop() {
    // #46/#187: the full image-transfer choreography surfaces as ONE action whose
    // steps nest a forEach(handle) loop over true-size capture + chunk download.
    // The hand-written FFI mirror must not silently drop captures, conditionals,
    // runtime chunk size, or shifted params.
    let s = store();
    let plan = s
        .action("app".into(), ActionVerb::ImportObjects)
        .expect("app.actions.importObjects");
    assert_eq!(plan.mode, "image-transfer");
    let bootstrap = plan
        .initiator
        .as_ref()
        .unwrap()
        .steps
        .iter()
        .find_map(|step| match step {
            EntryStep::Retry { steps, .. }
                if steps
                    .iter()
                    .any(|nested| matches!(nested, EntryStep::GetProp { prop: 0xd22b, .. })) =>
            {
                Some(steps.as_slice())
            }
            _ => None,
        })
        .expect("importObjects reuses the enumeration-prime retry");
    assert_bootstrap_tail_surfaces(bootstrap);

    assert!(plan.initiator.as_ref().unwrap().steps.iter().any(|step| matches!(
        step,
        EntryStep::Retry { steps, .. }
            if matches!(steps.as_slice(), [EntryStep::GetProp { prop: 0xd621, captures, .. }]
                if matches!(captures.as_slice(), [CaptureInfo { bind, source: CaptureSourceInfo::PtpU32Array, .. }]
                    if bind == "objectHandles"))
    )));

    // The forEach iterates the captured handle list, binding `handle`.
    let for_each = plan
        .initiator
        .as_ref()
        .unwrap()
        .steps
        .iter()
        .find_map(|st| match st {
            EntryStep::Loop {
                kind:
                    FfiLoopKind::ForEach {
                        collection,
                        bind,
                        body,
                    },
                ..
            } => Some((collection.as_str(), bind.as_str(), body)),
            _ => None,
        })
        .expect("importObjects nests a forEach over the handle list");
    assert_eq!(for_each.0, "objectHandles");
    assert_eq!(for_each.1, "handle");

    assert!(for_each.2.iter().any(|st| matches!(
        st,
        EntryStep::SendOp {
            op: 0x1008,
            captures,
            ..
        } if captures.iter().any(|c| c.bind == "objectReportedSize"
            && matches!(c.source, CaptureSourceInfo::ObjectInfoCompressedSize))
            && captures.iter().any(|c| c.bind == "objectTransferSize"
            && matches!(c.source, CaptureSourceInfo::ObjectInfoCompressedSize))
    )));
    assert!(for_each.2.iter().any(|st| matches!(
        st,
        EntryStep::If {
            slot,
            equals: 0xffff_ffff,
            then_steps,
            ..
        } if slot == "objectReportedSize"
            && matches!(then_steps.as_slice(), [EntryStep::SendOp { op: 0x9803, captures, .. }]
                if captures.iter().any(|c| c.bind == "objectTransferSize"
                    && matches!(c.source, CaptureSourceInfo::U64Le)))
    )));
    assert!(for_each.2.iter().any(|st| matches!(
        st,
        EntryStep::GetProp {
            prop: 0xd235,
            captures,
            ..
        } if captures.iter().any(|c| c.bind == "chunkSize"
            && matches!(c.source, CaptureSourceInfo::PropValue))
    )));
    let chunk = for_each
        .2
        .iter()
        .find_map(|st| match st {
            EntryStep::Loop {
                kind:
                    FfiLoopKind::Chunk {
                        total, size, body, ..
                    },
                ..
            } => Some((total.as_str(), size, body)),
            _ => None,
        })
        .expect("forEach body nests a chunk loop");
    assert_eq!(
        chunk.0, "objectTransferSize",
        "chunk total names the true transfer size slot"
    );
    assert!(
        matches!(chunk.1, FfiChunkSize::Runtime { slot } if slot == "chunkSize"),
        "chunk size comes from the captured 0xd235 property",
    );
    assert!(
        matches!(chunk.2.as_slice(), [EntryStep::SendOp { op: 0x101b, params, .. }]
            if matches!(params.as_slice(), [
                EntryParam::Runtime { slot: h, shift: 0, mask: None },
                EntryParam::Runtime { slot: o1, shift: 0, mask: Some(0xffff_ffff) },
                EntryParam::Runtime { slot: l, shift: 0, mask: None },
                EntryParam::Runtime { slot: o2, shift: 32, mask: None },
            ] if h == "handle" && o1 == "offset" && l == "length" && o2 == "offset")),
        "chunk body is the GetPartialObject download",
    );
}

#[test]
fn enumerate_objects_surfaces_response_selected_retries() {
    let plan = store()
        .action("app".into(), ActionVerb::EnumerateObjects)
        .expect("app.actions.enumerateObjects");
    assert_eq!(plan.initiator.as_ref().unwrap().steps.len(), 3);
    let EntryStep::Retry {
        steps,
        fallback_steps,
        when_response_codes,
        when_failure_classes,
        max_attempts,
        retry_delay_ms,
        tolerant,
    } = &plan.initiator.as_ref().unwrap().steps[0]
    else {
        panic!("expected enumeration-prime retry")
    };
    assert_eq!(when_response_codes, &[0x2013, 0x2019]);
    assert_eq!(when_failure_classes, &[FfiRetryFailureClass::Decode]);
    assert_eq!(*max_attempts, 5);
    assert_eq!(*retry_delay_ms, 100);
    assert!(!tolerant);
    assert!(fallback_steps.is_empty());
    assert_bootstrap_tail_surfaces(steps);

    for (step, prop) in plan.initiator.as_ref().unwrap().steps[1..]
        .iter()
        .zip([0xd620, 0xd621])
    {
        let EntryStep::Retry {
            steps,
            when_response_codes,
            when_failure_classes,
            max_attempts,
            retry_delay_ms,
            ..
        } = step
        else {
            panic!("expected property retry")
        };
        assert_eq!(when_response_codes, &[0x2002, 0x2013, 0x2019]);
        assert_eq!(when_failure_classes, &[FfiRetryFailureClass::Decode]);
        assert_eq!(*max_attempts, 3);
        assert_eq!(*retry_delay_ms, 1000);
        assert!(
            matches!(steps.as_slice(), [EntryStep::GetProp { prop: actual, .. }] if *actual == prop)
        );
    }
}

#[test]
fn selected_object_transfer_projects_the_canonical_per_handle_contract() {
    let s = store();
    let selected = s
        .selected_object_transfer("app".into())
        .expect("valid selected-object transfer contract")
        .expect("app selected-object transfer contract");

    assert_eq!(selected.params, ["handle"]);
    assert_eq!(selected.object_info_step_index, 0);
    assert_eq!(selected.transfer_size_slot, "objectTransferSize");
    assert_eq!(selected.chunk_size_slot, "chunkSize");
    assert!(selected.preparation_steps.iter().any(|step| matches!(
        step,
        EntryStep::SendOp { captures, .. }
            if captures.iter().any(|capture|
                capture.bind == selected.transfer_size_slot
                    && matches!(capture.source, CaptureSourceInfo::ObjectInfoCompressedSize))
    )));
    assert!(selected.preparation_steps.iter().any(|step| matches!(
        step,
        EntryStep::If { equals: 0xffff_ffff, then_steps, .. }
            if matches!(then_steps.as_slice(), [EntryStep::SendOp { captures, .. }]
                if captures.iter().any(|capture|
                    capture.bind == selected.transfer_size_slot
                        && matches!(capture.source, CaptureSourceInfo::U64Le)))
    )));
    assert!(selected.preparation_steps.iter().any(|step| matches!(
        step,
        EntryStep::GetProp { captures, .. }
            if captures.iter().any(|capture|
                capture.bind == selected.chunk_size_slot
                    && matches!(capture.source, CaptureSourceInfo::PropValue))
    )));
    assert!(selected.preparation_steps.iter().all(|step| !matches!(
        step,
        EntryStep::Loop {
            kind: FfiLoopKind::Chunk { .. },
            ..
        }
    )));

    assert_eq!(
        selected.read.initiator.as_ref().unwrap().params,
        ["handle", "offset", "length"]
    );
    assert!(matches!(
        selected.read.initiator.as_ref().unwrap().steps.as_slice(),
        [EntryStep::SendOp { params, .. }]
            if matches!(params.as_slice(), [
                EntryParam::Runtime { slot: h, shift: 0, mask: None },
                EntryParam::Runtime { slot: lo, shift: 0, mask: Some(0xffff_ffff) },
                EntryParam::Runtime { slot: len, shift: 0, mask: None },
                EntryParam::Runtime { slot: hi, shift: 32, mask: None },
            ] if h == "handle" && lo == "offset" && len == "length" && hi == "offset")
    ));
}

#[test]
fn selected_object_transfer_is_absent_without_the_canonical_actions() {
    let s = store();
    assert!(s
        .selected_object_transfer("ble".into())
        .expect("ble lookup")
        .is_none());
    assert!(s
        .selected_object_transfer("wireless-tether".into())
        .expect("wireless-tether lookup")
        .is_none());
    assert!(s
        .selected_object_transfer("missing".into())
        .expect("missing lookup")
        .is_none());
}

#[test]
fn action_misses_when_connection_does_not_declare_the_verb() {
    let s = store();
    // ble has no transfer actions.
    assert!(s.action("ble".into(), ActionVerb::GetObject).is_none());
    // app does NOT model DeleteObject (no wire-truth for reference app).
    assert!(s.action("app".into(), ActionVerb::DeleteObject).is_none());
    // Unknown connection.
    assert!(s
        .action("nonexistent".into(), ActionVerb::Shutter)
        .is_none());
}

#[test]
fn runtime_param_slot_surfaces_through_ffi() {
    let s = store();
    // The from-live-view image-transfer entry: 0x1018 carries a runtime slot the app binds.
    let plan = s
        .mode_entry(
            "app".into(),
            Some("shooting/stills".into()),
            "image-transfer".into(),
        )
        .expect("from-Stills image-import entry");
    let ModeEntryExecution::ReestablishConnection { exit_steps, .. } = &plan.execution else {
        panic!("expected re-establishment, got {:?}", plan.execution);
    };
    match &exit_steps[0] {
        EntryStep::SendOp { op, params, .. } => {
            assert_eq!(*op, 0x1018);
            assert!(matches!(
                &params[0],
                EntryParam::Runtime {
                    slot,
                    shift: 0,
                    mask: None,
                } if slot == "openCaptureTxId"
            ));
        }
        other => panic!("expected SendOp 0x1018, got {other:?}"),
    }
    assert!(exit_steps.iter().all(|step| !matches!(
        step,
        EntryStep::SendOp {
            op: 0x9050 | 0x9053,
            ..
        }
    )));
}

#[test]
fn from_tiers_applies_fw_overlay_through_ffi() {
    let s = ConfigStore::from_tiers(
        data("fuji/gfx100ii/gfx100ii.yaml"),
        Some(data("fuji/fuji.yaml")),
        vec![data("fuji/gfx100ii/fw2.40.yaml")],
    )
    .expect("tiered bundle loads");
    // The fw2.40 overlay applied: XLV connection still present (HTTPS is in extra),
    // and the rest of the seam still answers. Smoke that the merged store works.
    let xlv = &s.connections(Platform::Macos);
    assert!(xlv.iter().any(|c| c.id == "xlv"));
    // Manufacturer tier still resolves through the tiered constructor.
    assert!(matches!(
        s.value("initiatorGuid".into()),
        Some(ResolvedValue::Fixed { .. })
    ));
}

#[test]
fn detect_mode_from_observed_function_mode() {
    let s = store();
    let obs = vec![PropObservation {
        code: 0xdf01,
        value: 0x16,
    }];
    assert_eq!(
        s.detect_mode("app".into(), obs).as_deref(),
        Some("shooting/stills")
    );
}

#[test]
fn detect_mode_uses_the_connection_for_the_app_video_selector() {
    // #570: the connection argument selects connection-scoped detection.
    let s = store();
    let observe = |selector: Option<i64>| {
        let mut observed = vec![PropObservation {
            code: 0xdf01,
            value: 0x16,
        }];
        observed.extend(selector.map(|value| PropObservation {
            code: 0xd246,
            value,
        }));
        observed
    };
    assert_eq!(
        s.detect_mode("app".into(), observe(Some(1))).as_deref(),
        Some("shooting/video")
    );
    assert_eq!(
        s.detect_mode("wireless-tether".into(), observe(Some(1)))
            .as_deref(),
        Some("shooting/stills")
    );
    assert_eq!(
        s.detect_mode("app".into(), observe(Some(0))).as_deref(),
        Some("shooting/stills")
    );
    assert_eq!(
        s.detect_mode("app".into(), observe(None)).as_deref(),
        Some("shooting/stills"),
        "an unobserved selector falls back to stills"
    );

    // Consumer-visible consequences. Observed app video ops (including AF
    // lock/release 0x9026/0x9027) are available; stills-only 0x100e is not.
    let in_video =
        |op| s.operation_available("app".into(), "shooting/video".into(), op, observe(Some(1)));
    assert!(matches!(in_video(0x902c), Availability::Available));
    assert!(matches!(in_video(0x9020), Availability::Available));
    assert!(matches!(in_video(0x9026), Availability::Available));
    assert!(matches!(in_video(0x9027), Availability::Available));
    assert!(matches!(in_video(0x100e), Availability::WrongMode));
    // No direct in-session entry leaves video for image transfer; leaving
    // shooting/video for image-transfer requires BLE AP re-establishment
    // (matching shooting/stills -> image-transfer; docAppFw251, #605).
    assert!(s
        .mode_entry(
            "app".into(),
            Some("shooting/video".into()),
            "image-transfer".into()
        )
        .is_none());
}

#[test]
fn pcss_movie_mode_verbs_detection_and_scope_properties_cross_ffi() {
    let s = store();

    assert_eq!(
        parse_action_verb("startRecording".into()),
        Some(ActionVerb::StartRecording)
    );
    assert_eq!(
        parse_action_verb("stopRecording".into()),
        Some(ActionVerb::StopRecording)
    );
    assert_eq!(parse_action_verb("StartRecording".into()), None);
    assert_eq!(parse_action_verb("stop-recording".into()), None);

    // PCSS mode detection uses 0xD037 (257=shooting/video, 1=shooting/stills).
    assert_eq!(
        s.detect_mode(
            "wireless-tether".into(),
            vec![PropObservation {
                code: 0xd037,
                value: 257,
            }]
        )
        .as_deref(),
        Some("shooting/video")
    );
    assert_eq!(
        s.detect_mode(
            "wireless-tether".into(),
            vec![PropObservation {
                code: 0xd037,
                value: 1,
            }]
        )
        .as_deref(),
        Some("shooting/stills")
    );
    assert_eq!(
        s.detect_mode(
            "app".into(),
            vec![PropObservation {
                code: 0xd037,
                value: 257,
            }]
        ),
        None
    );

    // 0x100E is available in wireless-tether shooting/video and remains
    // WrongMode in app shooting/video.
    assert!(matches!(
        s.operation_available(
            "wireless-tether".into(),
            "shooting/video".into(),
            0x100e,
            vec![]
        ),
        Availability::Available
    ));
    assert!(matches!(
        s.operation_available("app".into(), "shooting/video".into(), 0x100e, vec![]),
        Availability::WrongMode
    ));

    let start_rec = s
        .action("wireless-tether".into(), ActionVerb::StartRecording)
        .expect("wireless-tether.actions.startRecording");
    assert_eq!(start_rec.mode, "shooting/video");
    assert!(matches!(
        start_rec.initiator.as_ref().unwrap().steps.as_slice(),
        [
            EntryStep::SetProp {
                prop: 0xd230,
                value: 1,
                tolerant: false,
                timeout_ms: None,
            },
            EntryStep::SetProp {
                prop: 0xd208,
                value: 0x0804,
                tolerant: false,
                timeout_ms: None,
            },
            EntryStep::SendOp {
                op: 0x100e,
                params,
                captures,
                repeat: 1,
                tolerant: false,
                timeout_ms: None,
            }
        ] if matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0 },
                EntryParam::Literal { value: 0 }
            ]
        ) && captures.is_empty()
    ));

    let stop_rec = s
        .action("wireless-tether".into(), ActionVerb::StopRecording)
        .expect("wireless-tether.actions.stopRecording");
    assert_eq!(stop_rec.mode, "shooting/video");
    assert!(matches!(
        stop_rec.initiator.as_ref().unwrap().steps.as_slice(),
        [
            EntryStep::SetProp {
                prop: 0xd208,
                value: 0x0080,
                tolerant: false,
                timeout_ms: None,
            },
            EntryStep::SendOp {
                op: 0x100e,
                params,
                captures,
                repeat: 1,
                tolerant: false,
                timeout_ms: None,
            }
        ] if matches!(
            params.as_slice(),
            [
                EntryParam::Literal { value: 0 },
                EntryParam::Literal { value: 0 }
            ]
        ) && captures.is_empty()
    ));

    assert!(s.action("app".into(), ActionVerb::StartRecording).is_none());
    assert!(s.action("app".into(), ActionVerb::StopRecording).is_none());

    // Scope selector labels and movie telemetry properties cross FFI cleanly.
    let props = s.properties();
    let scope_mode = props
        .iter()
        .find(|p| p.code == 0xd2a1)
        .expect("0xD2A1 crosses FFI");
    assert_eq!(scope_mode.name, "movieScopeMode");
    assert_eq!(scope_mode.ptype.as_deref(), Some("u16"));
    assert_eq!(scope_mode.access, Some(PropertyAccess::ReadWrite));
    assert_eq!(
        scope_mode
            .value_rows
            .iter()
            .map(|row| (row.raw, row.label.as_str()))
            .collect::<Vec<_>>(),
        [
            (1, "off"),
            (2, "waveform"),
            (3, "rgbParade"),
            (4, "vectorscope"),
        ]
    );

    for (code, expected_name, expected_type) in [
        (0xd24e, "movieMediaRecord", "u16"),
        (0xd284, "movieElapsedTime", "str"),
        (0xd285, "movieRemainingTime", "str"),
        (0xd292, "movieTimecode", "str"),
        (0xd2a2, "movieWaveformJpeg", "undef"),
        (0xd2a3, "movieVectorscopeJpeg", "undef"),
        (0xd2a8, "movieRgbParadeJpeg", "undef"),
        (0xd171, "focusPos", "i16"),
    ] {
        let prop = props
            .iter()
            .find(|p| p.code == code)
            .unwrap_or_else(|| panic!("{code:#06x} crosses FFI"));
        assert_eq!(prop.name, expected_name, "{code:#06x}");
        assert_eq!(prop.ptype.as_deref(), Some(expected_type), "{code:#06x}");
    }
}

#[test]
fn client_derived_friendly_name_defers_the_init_packet() {
    // #109: the PTP/IP friendly name is the host's OWN device name — client-derived
    // from the `terminalName` slot, identical to the BLE deviceNameString — NOT a
    // manifest literal. So the manifest exposes the policy (not a value), and
    // connection_init declines to bake the 82-byte packet: the consumer must fill
    // the name from session state (the adoption is #29). Packet-shape coverage lives
    // in protocol_primitives::build_app_init's own tests.
    let s = store();

    // The friendly name resolves to a client-derived runtime slot, not a literal.
    match s.value("initFriendlyName".into()) {
        Some(ResolvedValue::ClientDerived { runtime }) => assert_eq!(runtime, "terminalName"),
        other => panic!("expected client-derived initFriendlyName, got {other:?}"),
    }
    // The GUID is still a fixed manufacturer constant (correctly modeled).
    assert!(matches!(
        s.value("initiatorGuid".into()),
        Some(ResolvedValue::Fixed { .. })
    ));

    // Without a host-supplied name, the app init can't be assembled → None (was the
    // 82-byte packet before #109). usb declares no init shape → None.
    assert!(s.connection_init("app".into()).is_none());
    assert!(s.connection_init("usb".into()).is_none());

    let init = s
        .connection_init_with_runtime(
            "app".into(),
            vec![KeyValue {
                key: "terminalName".into(),
                value: "abcdefghijklmnopqr".into(),
            }],
        )
        .expect("runtime terminalName assembles app init packet");
    assert_eq!(init.friendly_name, "abcdefghijklmnopqr");
    assert_eq!(init.name_field_byte_count, 54);
    assert_eq!(
        init.guid,
        vec![
            0xf2, 0xe4, 0x53, 0x8f, 0xad, 0xa5, 0x48, 0x5d, 0x87, 0xb2, 0x7f, 0x0b, 0xd3, 0xd5,
            0xde, 0xd0
        ]
    );
    assert_eq!(init.packet.len(), 82);
    let encoded_name = "abcdefghijklmnopqr"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    assert_eq!(&init.packet[28..64], encoded_name);
    assert_eq!(&init.packet[64..82], &[0; 18]);
    assert!(s
        .connection_init_with_runtime("app".into(), vec![])
        .is_none());
    assert!(s
        .connection_init_with_runtime(
            "wireless-tether".into(),
            vec![KeyValue {
                key: "terminalName".into(),
                value: "iphone".into(),
            }],
        )
        .is_none());
    let pcss_identity = s
        .connection_init_identity_with_runtime(
            "wireless-tether".into(),
            vec![KeyValue {
                key: "terminalName".into(),
                value: "iphone".into(),
            }],
        )
        .expect("PCSS identity resolves through the common policy");
    assert_eq!(pcss_identity.guid, init.guid);
    assert_eq!(pcss_identity.friendly_name, "iphone");
}

#[test]
fn normalize_client_name_produces_the_terminal_name_for_the_init() {
    // #139: the host normalizes its raw device name once; the result is the single
    // `terminalName` value driving BOTH the BLE deviceNameString and the PTP/IP
    // friendly name, so the two channels agree (#109) with no name logic in Swift.
    let name = normalize_client_name(" Eric's iPad Pro ".into());
    assert_eq!(name, "eric-s-ipad-pro");
    // Fits the 54-byte UTF-16LE name field (chars * 2 + 2-byte NUL).
    assert!(name.chars().count() * 2 + 2 <= 54);

    let s = store();
    let init = s
        .connection_init_with_runtime(
            "app".into(),
            vec![KeyValue {
                key: "terminalName".into(),
                value: name.clone(),
            }],
        )
        .expect("the normalized name assembles the app init packet");
    assert_eq!(init.friendly_name, name);
    assert_eq!(init.packet.len(), 82);
}

#[test]
fn connection_info_carries_per_connection_traits() {
    let s = store();
    let conns = s.connections(Platform::Macos); // app + wireless-tether both visible
    let app = conns.iter().find(|c| c.id == "app").expect("app present");
    assert!(app.command_listener_volatile);
    assert_eq!(app.init_shape.as_deref(), Some("app82"));
    assert!(matches!(
        app.shutter_recipe,
        Some(ShutterRecipe::AppPostview)
    ));
    assert!(matches!(
        app.live_view_delivery.as_ref().map(|d| &d.kind),
        Some(LiveViewDeliveryKind::Stream)
    ));

    let app_delivery = app.live_view_delivery.as_ref().unwrap();
    assert!(app_delivery.simulation_fixture.is_none());
    let timing = app_delivery.simulation_timing.as_ref().unwrap();
    assert_eq!(timing.frame_interval_ms, 16);
    let pause = timing.periodic_pause.as_ref().unwrap();
    assert_eq!((pause.every_ms, pause.duration_ms), (13000, 1200));

    let postview = app.postview.as_ref().expect("app postview capture");
    assert_eq!(postview.mode, "shooting/stills");
    assert_eq!(
        (postview.selector_property, postview.selector_value),
        (0xd246, 0)
    );
    assert_eq!((postview.capture_op, postview.read_op), (0x100e, 0x9022));
    assert_eq!(postview.capture_params, vec![0, 0]);
    assert!(matches!(postview.fixture, PostviewFixture::Jpeg640x480));
    assert_eq!(postview.event_transaction_id, 1);
    assert_eq!(
        (postview.pending.code, postview.pending.delay_ms),
        (0xc004, 145)
    );
    assert_eq!(
        (postview.ready.code, postview.ready.delay_ms),
        (0xc001, 538)
    );
    assert_eq!(
        (postview.complete.code, postview.complete.delay_ms),
        (0x400d, 359)
    );
    assert_eq!(postview.ready.counter_offset, 1);

    let wt = conns
        .iter()
        .find(|c| c.id == "wireless-tether")
        .expect("tether present");
    let lv = wt
        .live_view_delivery
        .as_ref()
        .expect("tether polls live view");
    assert!(matches!(lv.kind, LiveViewDeliveryKind::Poll));
    assert_eq!(lv.poll_op, Some(0x9018)); // hex string → u16 across the FFI
    assert!(lv.simulation_timing.is_none());
    assert!(matches!(
        lv.simulation_fixture,
        Some(FfiLiveViewSimulationFixture::Jpeg1024x768)
    ));
    assert!(matches!(
        wt.shutter_recipe,
        Some(ShutterRecipe::WirelessTether3Beat)
    ));
    assert!(wt.postview.is_none());
    assert!(!wt.command_listener_volatile);
}

#[test]
fn autofocus_actions_cross_the_hand_written_ffi_seam() {
    let s = store();
    let lock = s
        .action("app".into(), ActionVerb::AutofocusLock)
        .expect("app autofocusLock action");
    assert_eq!(
        lock.initiator.as_ref().unwrap().params,
        vec!["afArea".to_string()]
    );
    assert!(matches!(
        lock.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp { op: 0x9026, .. }
    ));
    // The AF await surfaces as an event-source AwaitUntil (event 0xC005 -> poll 0xD212, #723).
    assert!(matches!(
        &lock.initiator.as_ref().unwrap().steps[1],
        EntryStep::AwaitUntil {
            source: FfiAwaitSource::Event {
                code: 0xc005,
                then_poll: Some(0xd212)
            },
            ..
        }
    ));
    let release = s
        .action("app".into(), ActionVerb::AutofocusRelease)
        .expect("app autofocusRelease action");
    assert!(matches!(
        release.initiator.as_ref().unwrap().steps[0],
        EntryStep::SendOp { op: 0x9027, .. }
    ));
    let pcss_lock = s
        .action("wireless-tether".into(), ActionVerb::AutofocusLock)
        .expect("wireless-tether autofocusLock action");
    let pcss_initiator = pcss_lock.initiator.as_ref().expect("PCSS lock initiator");
    assert_eq!(pcss_initiator.params.len(), 1);
    assert_eq!(pcss_initiator.params[0].name, "focusArea");
    assert!(matches!(
        pcss_initiator.params[0].kind,
        ActionCatalogParameterKind::String
    ));
    assert!(!pcss_initiator.params[0].required);
    assert!(matches!(
        &pcss_initiator.steps[0],
        EntryStep::SetPropRuntime {
            prop: 0xd395,
            slot,
            if_missing: FfiMissingRuntimeValue::Skip,
            ..
        } if slot == "focusArea"
    ));
    assert!(matches!(
        &pcss_initiator.steps[5],
        EntryStep::AwaitUntil {
            source: FfiAwaitSource::Poll { prop: 0xd209 },
            captures,
            timeout_ms: 3000,
            interval_ms: 25,
            ..
        } if captures.len() == 1
            && captures[0].bind == "autofocusResult"
            && matches!(captures[0].source, CaptureSourceInfo::PropValue)
    ));
    assert!(matches!(
        pcss_lock.responder.expect("PCSS lock responder").mutation,
        ResponderMutation::PropertyTransition {
            target: 0xd209,
            initial: Some(1),
            terminal: PropertyTransitionTerminal::Parameter { ref parameter },
            settle_after_polls: 2,
        } if parameter == "result"
    ));

    let pcss_release = s
        .action("wireless-tether".into(), ActionVerb::AutofocusRelease)
        .expect("wireless-tether autofocusRelease action");
    assert!(matches!(
        pcss_release
            .responder
            .expect("PCSS release responder")
            .mutation,
        ResponderMutation::PropertyTransition {
            target: 0xd209,
            initial: None,
            terminal: PropertyTransitionTerminal::Fixed { value: 4 },
            settle_after_polls: 0,
        }
    ));

    let properties = s.properties();
    let d208 = properties
        .iter()
        .find(|property| property.code == 0xd208)
        .expect("D208 crosses FFI");
    assert_eq!(d208.name, "pcssCaptureFunction");
    assert_eq!(d208.kind, PropertyKind::Scaffold);
    assert!(d208
        .value_rows
        .iter()
        .any(|row| row.raw == 0xa000 && row.label == "instantAf"));
    assert!(d208
        .value_rows
        .iter()
        .any(|row| row.raw == 0x0200 && row.label == "s1On"));
    assert!(d208
        .value_rows
        .iter()
        .any(|row| row.raw == 0x0004 && row.label == "s1Off"));
    let d230 = properties
        .iter()
        .find(|property| property.code == 0xd230)
        .expect("D230 crosses FFI");
    assert_eq!(d230.name, "pcssForceMode");
    assert_eq!(d230.kind, PropertyKind::Scaffold);
    assert_eq!(d230.value_rows.len(), 1);
    assert_eq!(d230.value_rows[0].raw, 1);
}

#[test]
fn camera_identity_surfaces_manifest_identity() {
    let s = store();
    let identity = s.camera_identity();
    assert_eq!(identity.manufacturer, "FUJIFILM");
    assert_eq!(identity.model, "GFX100 II");
    assert_eq!(identity.firmware, "2.30");
    assert!(identity
        .identities
        .iter()
        .any(|kv| kv.key == "ptpDeviceName" && kv.value == "GFX100 II"));
}

#[test]
fn property_catalog_enumerates_through_ffi() {
    let s = store();
    let cat = s.properties();
    assert!(
        cat.len() > 20,
        "the catalog enumerates many props: {}",
        cat.len()
    );
    // A representative scalar property surfaces with its metadata.
    let aperture = cat
        .iter()
        .find(|p| p.code == 0x5007)
        .expect("aperture in the catalog");
    assert_eq!(aperture.name, "aperture");
    assert_eq!(aperture.ptp_name.as_deref(), Some("FNumber"));
    assert_eq!(aperture.ptype.as_deref(), Some("u16"));
    assert_eq!(aperture.access, Some(PropertyAccess::ReadWrite));
    assert_eq!(aperture.kind, PropertyKind::Setting);
    assert!(aperture
        .evidence
        .iter()
        .any(|evidence| evidence == "docLiveControls"));
    for code in [0xd039, 0xd1bc, 0xd208, 0xd21c, 0xd230, 0xd207] {
        let property = cat
            .iter()
            .find(|property| property.code == code)
            .unwrap_or_else(|| panic!("scaffold property 0x{code:04x} in the catalog"));
        assert_eq!(property.kind, PropertyKind::Scaffold);
    }
    let pcss_live_view_selector = cat
        .iter()
        .find(|property| property.code == 0xd1bc)
        .expect("PCSS live-view selector in the catalog");
    assert_eq!(pcss_live_view_selector.name, "pcssLiveViewSelector");
    assert_eq!(pcss_live_view_selector.ptype.as_deref(), Some("u16"));
    assert_eq!(
        pcss_live_view_selector.access,
        Some(PropertyAccess::ReadWrite)
    );
    // The newly-declared 0xD212 member is enumerable.
    assert!(cat
        .iter()
        .any(|p| p.code == 0xd028 && p.name == "depthOfField"));
    let chunk_size = cat
        .iter()
        .find(|p| p.code == 0xd235)
        .expect("reference app import chunk-size property in the catalog");
    assert_eq!(chunk_size.ptype.as_deref(), Some("u32"));
    assert_eq!(
        chunk_size.initial_value,
        Some(DescriptorValue::Int { value: 0x00bf_ffe0 })
    );
}

#[test]
fn operation_and_property_catalog_safety_crosses_the_ffi_seam() {
    let store = consolidated_store();
    let operations = store.operations();
    assert!(operations.len() >= 20);

    let generated = operations
        .iter()
        .find(|operation| operation.code == 0x1001)
        .expect("generated GetDeviceInfo inventory row");
    assert_eq!(generated.name, "GetDeviceInfo");
    assert_eq!(generated.kind, OperationKind::AdvertisedOnly);
    assert!(generated
        .observed_scopes
        .iter()
        .any(|scope| scope.connection == "usb"
            && scope.mode == "shooting/stills"
            && scope.state == "descriptor-enumeration"));
    assert_eq!(generated.evidence, ["canonicalObservation"]);
    assert!(matches!(
        store.operation_available("usb".into(), "shooting/stills".into(), 0x1001, vec![]),
        Availability::Unavailable
    ));

    let authored = operations
        .iter()
        .find(|operation| operation.code == 0x1002)
        .expect("authored OpenSession row");
    assert_eq!(authored.kind, OperationKind::Executable);

    let properties = store.properties();
    let catalog_only = properties
        .iter()
        .find(|property| property.code == 0x5001)
        .expect("generated BatteryLevel property");
    assert_eq!(catalog_only.kind, PropertyKind::CatalogOnly);
    assert_eq!(catalog_only.name, "BatteryLevel");
    assert_eq!(catalog_only.ptp_name, None);
    assert_eq!(catalog_only.descriptor_form.as_deref(), Some("range"));
    assert_eq!(
        catalog_only.descriptor_source,
        Some(DescriptorSource::Camera)
    );
    assert!(catalog_only
        .observed_scopes
        .iter()
        .any(|scope| scope.connection == "usb"));
    assert_eq!(catalog_only.evidence, ["canonicalObservation"]);

    let white_balance = properties
        .iter()
        .find(|property| property.code == 0x5005)
        .expect("generated WhiteBalance property");
    assert!(matches!(
        white_balance.values.first(),
        Some(DescriptorValue::Int { value: 2 })
    ));
}

#[test]
fn firmware_audit_inventory_does_not_extend_callable_ffi_scopes() {
    let store = consolidated_store();
    let operations = store.operations();
    for code in [
        0x1001, 0x1004, 0x1005, 0x1006, 0x100c, 0x100d, 0x100f, 0x1017, 0x900c, 0x900d, 0x901d,
        0x9801, 0x9802, 0x9805,
    ] {
        let operation = operations.iter().find(|op| op.code == code).unwrap();
        assert_eq!(operation.kind, OperationKind::AdvertisedOnly);
        assert!(!operation.observed_scopes.is_empty());
        for scope in &operation.observed_scopes {
            assert!(matches!(
                store.operation_available(
                    scope.connection.clone(),
                    scope.mode.clone(),
                    code,
                    vec![]
                ),
                Availability::Unavailable
            ));
        }
    }

    for (code, connection, mode) in [
        (0x9018, "usb", "shooting/stills"),
        (0x9018, "usb", "shooting/stills/pc-priority"),
        (0x9018, "usb", "shooting/video"),
        (0x101b, "usb", "card-reader"),
        (0x101b, "usb", "tether-auto"),
        (0x9803, "usb", "card-reader"),
        (0x9803, "usb", "tether-auto"),
    ] {
        let operation = operations.iter().find(|op| op.code == code).unwrap();
        assert!(operation
            .observed_scopes
            .iter()
            .any(|scope| scope.connection == connection && scope.mode == mode));
        assert!(!matches!(
            store.operation_available(connection.into(), mode.into(), code, vec![]),
            Availability::Available
        ));
    }
    for (code, connection, mode) in [
        (0x9018, "wireless-tether", "shooting/stills"),
        (0x9018, "wireless-tether", "shooting/video"),
        (0x101b, "app", "image-transfer"),
        (0x101b, "app", "reserved-photo-receive"),
        (0x9803, "app", "image-transfer"),
    ] {
        assert!(matches!(
            store.operation_available(connection.into(), mode.into(), code, vec![]),
            Availability::Available
        ));
    }

    let properties = store.properties();
    for (code, expected) in [(0xd173, vec![1, 3]), (0xd174, vec![1, 2, 3])] {
        let property = properties.iter().find(|prop| prop.code == code).unwrap();
        assert_eq!(property.kind, PropertyKind::CatalogOnly);
        assert_eq!(property.descriptor_source, Some(DescriptorSource::Camera));
        assert_eq!(
            property.values,
            expected
                .into_iter()
                .map(|value| DescriptorValue::Int { value })
                .collect::<Vec<_>>()
        );
        assert!(
            property.value_rows.is_empty(),
            "quality meanings remain unknown"
        );
    }
}

#[test]
fn string_descriptor_values_cross_the_ffi_seam() {
    let store = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0x5003":
    name: imageSize
    type: str
    access: readWrite
    descriptor: { form: enum, values: ["4000x2664", "4000x2248"] }
"#
        .into(),
        None,
    )
    .expect("string descriptor manifest loads");

    let property = store
        .properties()
        .into_iter()
        .find(|property| property.code == 0x5003)
        .expect("string descriptor property");
    assert_eq!(
        property.values,
        [
            DescriptorValue::Str {
                value: "4000x2664".into()
            },
            DescriptorValue::Str {
                value: "4000x2248".into()
            },
        ]
    );
}

#[test]
fn focus_grid_and_af_packing_are_data_driven() {
    let s = store();
    // #135: the AF grid is manifest data, not a Swift constant.
    let grid = s.focus_grid().expect("gfx100ii declares a focus grid");
    assert_eq!((grid.columns, grid.rows), (9, 6));
    // The app packs a live-view tap into the 0x9026 param using the manifest grid.
    // A tap in cell (5,4) with default 4:3 aspect is the wire-confirmed 0x04030504.
    assert_eq!(
        pack_af_area(0.45, 0.5, grid.columns, grid.rows, None),
        0x0403_0504
    );
    // A prior 0xD17C lock carries its aspect forward into the next pack.
    assert_eq!(
        pack_af_area(0.0, 0.0, grid.columns, grid.rows, Some(0x1009_0101)) >> 16,
        0x1009
    );
}

#[test]
fn media_format_table_classifies_objects_through_ffi() {
    let s = store();
    let raf = s.media_format(0xb103).expect("RAF in the format table");
    assert_eq!(raf.name, "raf");
    assert_eq!(raf.vendor.as_deref(), Some("fuji"));
    assert_eq!(raf.category, MediaFormatCategory::Raw);
    assert!(raf.is_raw && !raf.is_movie);
    // #101: the embedded-JPEG locator reaches the app through the FFI, so it can
    // GetPartialObject the embedded JPG (magic + big-endian offset/length @ 0x54/0x58).
    let ej = raf
        .embedded_jpeg
        .as_ref()
        .expect("RAF carries an embedded-JPEG locator");
    assert_eq!(ej.magic, "FUJIFILMCCD-RAW");
    assert_eq!(ej.offset_at, 0x54);
    assert_eq!(ej.length_at, 0x58);
    assert!(ej.big_endian, "RAF header fields are big-endian");

    let heif = s.media_format(0xb105).expect("HEIF in the format table");
    assert_eq!(heif.name, "heif");
    assert_eq!(heif.vendor.as_deref(), Some("fuji"));
    assert_eq!(heif.category, MediaFormatCategory::Heif);
    assert!(!heif.is_raw && !heif.is_movie);
    assert!(heif.embedded_jpeg.is_none());

    let standard_heif = s
        .media_format(0x3812)
        .expect("standard PTP HEIF in the format table");
    assert_eq!(standard_heif.name, "heif");
    assert_eq!(standard_heif.vendor.as_deref(), Some("standard"));
    assert_eq!(standard_heif.category, MediaFormatCategory::Heif);
    assert!(!standard_heif.is_raw && !standard_heif.is_movie);
    assert!(standard_heif.embedded_jpeg.is_none());
    assert!(standard_heif.is_photos_compatible);

    let mov = s.media_format(0x300d).expect("MOV in the table");
    assert_eq!(mov.category, MediaFormatCategory::Movie);
    assert!(mov.is_movie && !mov.is_raw);

    let jpeg = s.media_format(0x3801).expect("JPEG in the table");
    assert_eq!(jpeg.category, MediaFormatCategory::Jpeg);
    assert!(!jpeg.is_raw && !jpeg.is_movie);
    // A non-RAW format carries no embedded-JPEG locator.
    assert!(jpeg.embedded_jpeg.is_none());

    // #136: photos-compatibility is data: JPEG/HEIF/RAF/MOV are all full assets the
    // app may hand to the OS photo library, without its own still/movie tables.
    assert!(jpeg.is_photos_compatible);
    assert!(heif.is_photos_compatible);
    assert!(raf.is_photos_compatible);
    assert!(mov.is_photos_compatible);
    // The reported-size sentinel is data, not a hardcoded 0xFFFFFFFF in Swift.
    assert_eq!(s.object_info_size_sentinel(), Some(0xffff_ffff));

    // An unknown / unlisted format code -> None.
    assert!(s.media_format(0x9999).is_none());
}

#[test]
fn media_format_categories_cover_other_bundled_manifests_and_other_variant() {
    let xa7 = ConfigStore::from_bundle(data("fuji/xa7/xa7.yaml"), Some(data("fuji/fuji.yaml")))
        .expect("xa7 bundle loads");
    let jpeg = xa7.media_format(0x3801).expect("X-A7 JPEG in table");
    assert_eq!(jpeg.category, MediaFormatCategory::Jpeg);
    assert!(!jpeg.is_raw && !jpeg.is_movie);

    let consolidated = ConfigStore::from_bundle(
        data("fuji/gfx100ii/gfx100ii.consolidated.yaml"),
        Some(data("fuji/fuji.yaml")),
    )
    .expect("consolidated bundle loads");
    assert_eq!(
        consolidated.media_format(0x3801).unwrap().category,
        MediaFormatCategory::Jpeg
    );
    assert_eq!(
        consolidated.media_format(0x3812).unwrap().category,
        MediaFormatCategory::Heif
    );
    assert_eq!(
        consolidated.media_format(0xb103).unwrap().category,
        MediaFormatCategory::Raw
    );
    assert_eq!(
        consolidated.media_format(0xb105).unwrap().category,
        MediaFormatCategory::Heif
    );
    assert_eq!(
        consolidated.media_format(0x300d).unwrap().category,
        MediaFormatCategory::Movie
    );

    let synthetic = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
media:
  formats:
    "0x3001": { name: association, vendor: standard, category: other }
    "0xb103": { name: rawOnly, vendor: test, category: raw }
    "0x300d": { name: movieOnly, vendor: standard, category: movie }
"#
        .to_string(),
        None,
    )
    .expect("synthetic bundle loads");
    let other = synthetic.media_format(0x3001).expect("other format");
    assert_eq!(other.category, MediaFormatCategory::Other);
    assert!(!other.is_raw && !other.is_movie);

    let raw_only = synthetic.media_format(0xb103).expect("raw format");
    assert_eq!(raw_only.category, MediaFormatCategory::Raw);
    assert!(raw_only.is_raw && !raw_only.is_movie);

    let movie_only = synthetic.media_format(0x300d).expect("movie format");
    assert_eq!(movie_only.category, MediaFormatCategory::Movie);
    assert!(movie_only.is_movie && !movie_only.is_raw);
}

#[test]
fn property_and_operation_dispositions_cross_the_ffi() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0x5010":
    name: exposureBias
    type: i16
    dispositions: [{ disposition: valueless, evidence: [propertyFixture, sharedFixture], when: { prop: "0x500e", eq: 1 } }]
  "0x500a":
    name: focusMode
    type: u16
    dispositions: [{ disposition: silentRefusal }]
operations:
  "0x9026":
    name: afLock
    dispositions: [{ disposition: silentRefusal, evidence: [operationFixture, sharedFixture], when: { prop: "0x500a", eq: 1 } }]
"#;
    let store = ConfigStore::from_bundle(body.into(), None).expect("manifest loads");
    let props = store.properties();
    let bias = props.iter().find(|p| p.code == 0x5010).expect("0x5010");
    assert_eq!(bias.dispositions.len(), 1);
    assert_eq!(
        bias.dispositions[0].disposition,
        PropertyDispositionKind::Valueless
    );
    assert!(bias.dispositions[0].when.is_some());
    assert_eq!(
        bias.dispositions[0].evidence,
        ["propertyFixture", "sharedFixture"]
    );
    let focus = props.iter().find(|p| p.code == 0x500a).expect("0x500a");
    assert_eq!(
        focus.dispositions[0].disposition,
        PropertyDispositionKind::SilentRefusal
    );
    assert!(focus.dispositions[0].evidence.is_empty());
    let ops = store.operations();
    let op = ops.iter().find(|o| o.code == 0x9026).expect("0x9026");
    assert_eq!(op.dispositions.len(), 1);
    assert_eq!(
        op.dispositions[0].disposition,
        OperationDispositionKind::SilentRefusal
    );
    assert_eq!(
        op.dispositions[0].evidence,
        ["operationFixture", "sharedFixture"]
    );
}

#[test]
fn a_disposition_with_an_unconvertible_when_is_dropped_whole() {
    // `when: null` on the FFI record means *unconditional*, so a predicate that
    // fails to cross must take its disposition with it. This preserves the
    // predicate's scope even when the disposition carries evidence.
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0x5010":
    name: exposureBias
    type: i16
    dispositions: [{ disposition: valueless, evidence: [propertyFixture], when: { prop: "0xzz", eq: 1 } }]
operations:
  "0x9026":
    name: afLock
    dispositions: [{ disposition: silentRefusal, evidence: [operationFixture], when: { prop: "0xzz", eq: 1 } }]
"#;
    let store = ConfigStore::from_bundle(body.into(), None).expect("manifest loads");
    let props = store.properties();
    let bias = props.iter().find(|p| p.code == 0x5010).expect("0x5010");
    assert!(
        bias.dispositions.is_empty(),
        "a disposition with an unconvertible `when` is dropped, not surfaced unconditional"
    );
    let ops = store.operations();
    let op = ops.iter().find(|o| o.code == 0x9026).expect("0x9026");
    assert!(op.dispositions.is_empty());
}

#[test]
fn descriptor_unsupported_delegates_scope_prefix_and_predicate_matching() {
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: DescriptorScope, firmware: "1" }
properties:
  "0x5001":
    name: exactScoped
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        connections: [app]
        modes: [shooting/stills]
  "0x5002":
    name: prefixScoped
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        connections: [app]
        modes: [shooting]
  "0x5003":
    name: connectionWildcard
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        modes: [shooting]
  "0x5004":
    name: modeWildcard
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        connections: [legacy-app]
  "0x5005":
    name: fullWildcard
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
  "0x5006":
    name: predicateScoped
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        connections: [app]
        modes: [shooting]
        when: { prop: "0x500e", eq: 1 }
  "0x5007":
    name: negatedPredicateScoped
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        when: { not: { prop: "0x500e", eq: 1 } }
  "0x5008":
    name: otherDispositionsOnly
    type: u16
    dispositions:
      - disposition: valueless
      - disposition: silentRefusal
      - disposition: directReadRefused
        responseCode: "0x2007"
  "0x5009":
    name: multiDisposition
    type: u16
    dispositions:
      - disposition: descriptorUnsupported
        connections: [usb]
        modes: [tether]
      - disposition: descriptorUnsupported
        connections: [app]
        modes: [shooting/video]
        when: { prop: "0x500e", eq: 2 }
  "0x500a":
    name: emptyPayloadScoped
    type: u32
    dispositions:
      - disposition: descriptorEmptyPayload
        connections: [app]
        modes: [shooting]
"#;
    let store = ConfigStore::from_bundle(body.into(), None).expect("manifest loads");
    let obs = |value| {
        vec![PropObservation {
            code: 0x500e,
            value,
        }]
    };

    // Exact connection + mode match.
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5001,
        vec![]
    ));
    assert!(!store.descriptor_unsupported(
        "usb".into(),
        Some("shooting/stills".into()),
        0x5001,
        vec![]
    ));
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/video".into()),
        0x5001,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("app".into(), Some("shooting".into()), 0x5001, vec![]));
    assert!(!store.descriptor_unsupported("app".into(), None, 0x5001, vec![]));

    // Mode-prefix matching: `shooting` covers exact and slash-delimited descendants only.
    assert!(store.descriptor_unsupported("app".into(), Some("shooting".into()), 0x5002, vec![]));
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5002,
        vec![]
    ));
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills/manual".into()),
        0x5002,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("app".into(), Some("shooting2".into()), 0x5002, vec![]));
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("image-transfer".into()),
        0x5002,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("app".into(), None, 0x5002, vec![]));

    // Empty connections wildcard matches any connection when mode matches.
    assert!(store.descriptor_unsupported(
        "usb".into(),
        Some("shooting/stills".into()),
        0x5003,
        vec![]
    ));
    assert!(store.descriptor_unsupported(
        "legacy-app".into(),
        Some("shooting".into()),
        0x5003,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("usb".into(), None, 0x5003, vec![]));

    // Empty modes wildcard matches any mode including None on the declared connection.
    assert!(store.descriptor_unsupported("legacy-app".into(), None, 0x5004, vec![]));
    assert!(store.descriptor_unsupported(
        "legacy-app".into(),
        Some("photo-viewer".into()),
        0x5004,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("usb".into(), None, 0x5004, vec![]));

    // Both connections and modes empty act as full wildcards.
    assert!(store.descriptor_unsupported("any".into(), None, 0x5005, vec![]));
    assert!(store.descriptor_unsupported("any".into(), Some("anything".into()), 0x5005, vec![]));

    // `when`-predicated disposition evaluates against caller-supplied observed props.
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5006,
        vec![]
    ));
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5006,
        obs(2)
    ));
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5006,
        obs(1)
    ));
    assert!(!store.descriptor_unsupported(
        "usb".into(),
        Some("shooting/stills".into()),
        0x5006,
        obs(1)
    ));
    assert!(!store.descriptor_unsupported("app".into(), None, 0x5006, obs(1)));

    // Negated `when` matches canonical `camera-config` predicate evaluation.
    assert!(store.descriptor_unsupported("app".into(), None, 0x5007, vec![]));
    assert!(store.descriptor_unsupported("app".into(), None, 0x5007, obs(2)));
    assert!(!store.descriptor_unsupported("app".into(), None, 0x5007, obs(1)));

    // Non-descriptorUnsupported dispositions do not trigger descriptor_unsupported.
    assert!(!store.descriptor_unsupported("app".into(), None, 0x5008, vec![]));
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5008,
        vec![]
    ));

    // Multiple dispositions: matching any entry returns true.
    assert!(store.descriptor_unsupported("usb".into(), Some("tether".into()), 0x5009, vec![]));
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/video".into()),
        0x5009,
        vec![]
    ));
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/video".into()),
        0x5009,
        obs(2)
    ));

    // `descriptorEmptyPayload` yields no usable descriptor and returns true in scope.
    assert!(store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x500a,
        vec![]
    ));
    assert!(!store.descriptor_unsupported(
        "usb".into(),
        Some("shooting/stills".into()),
        0x500a,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("app".into(), None, 0x500a, vec![]));

    // Unknown property code returns false.
    assert!(!store.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0xdead,
        vec![]
    ));
    assert!(!store.descriptor_unsupported("legacy-app".into(), None, 0xdead, vec![]));
}

#[test]
fn gfx100ii_descriptor_empty_payload_reports_descriptor_unsupported() {
    let s = store();
    for code in [0xd240u16, 0xd209] {
        assert!(s.descriptor_unsupported("app".into(), None, code, vec![]));
        assert!(s.descriptor_unsupported(
            "app".into(),
            Some("shooting/stills".into()),
            code,
            vec![]
        ));
        assert!(s.descriptor_unsupported(
            "app".into(),
            Some("shooting/video".into()),
            code,
            vec![]
        ));
        assert!(!s.descriptor_unsupported(
            "usb".into(),
            Some("shooting/stills".into()),
            code,
            vec![]
        ));
        assert!(!s.descriptor_unsupported(
            "wireless-tether".into(),
            Some("shooting/stills".into()),
            code,
            vec![]
        ));
    }
    assert!(!s.descriptor_unsupported(
        "app".into(),
        Some("shooting/stills".into()),
        0x5007,
        vec![]
    ));
}

// ---------------------------------------------------------------------------
// G3 codec seam (#133) — PTP/IP framing + dataset codecs. Fixtures are built
// with the same ptp-core / protocol-primitives primitives the FFI wraps, so
// each test proves the exposed parser is the inverse of the real encoder.
// ---------------------------------------------------------------------------

use ptp_core::{
    DevicePropDesc, EventPacket, ObjectInfo, OperationResponse, PropForm, PropValue, PtpIpPacket,
    Writer,
};

#[test]
fn build_command_is_byte_exact_per_framing() {
    // Compressed OpenSession(0x1002), tid 1, param 1 — no DataPhaseInfo field.
    assert_eq!(
        build_command(PtpFraming::Compressed, 0x1002, 1, vec![1]).unwrap(),
        vec![0x10, 0, 0, 0, 0x01, 0x00, 0x02, 0x10, 0x01, 0, 0, 0, 0x01, 0, 0, 0],
    );
    // Standard framing carries DataPhaseInfo (=1) before the opcode.
    assert_eq!(
        build_command(PtpFraming::Standard, 0x1002, 1, vec![1]).unwrap(),
        vec![
            0x16, 0, 0, 0, // length 22
            0x06, 0, 0, 0, // type OperationRequest
            0x01, 0, 0, 0, // data phase info
            0x02, 0x10, // op 0x1002
            0x01, 0, 0, 0, // tid
            0x01, 0, 0, 0, // param
        ],
    );
    // USB container: GetDeviceInfo(0x1001), tid 0, no params.
    assert_eq!(
        build_command(PtpFraming::Usb, 0x1001, 0, vec![]).unwrap(),
        vec![0x0c, 0, 0, 0, 0x01, 0x00, 0x01, 0x10, 0x00, 0x00, 0x00, 0x00],
    );
}

#[test]
fn build_data_round_trips_through_parse_data_payload() {
    let payload = vec![0xde, 0xad, 0xbe, 0xef, 0x01];
    for framing in [
        PtpFraming::Standard,
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ] {
        let frame = build_data(framing, 0x1009, 9, payload.clone()).unwrap();
        assert_eq!(parse_data_payload(framing, frame).unwrap(), payload);
    }
    // USB retains the operation code in its type-2 container header.
    assert_eq!(
        build_data(PtpFraming::Usb, 0x1009, 7, vec![0xde, 0xad, 0xbe, 0xef]).unwrap(),
        vec![0x10, 0, 0, 0, 0x02, 0x00, 0x09, 0x10, 0x07, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef,]
    );
    let usb_data = vec![
        0x10, 0, 0, 0, 0x02, 0x00, 0x09, 0x10, 0x07, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef,
    ];
    assert_eq!(
        parse_data_payload(PtpFraming::Usb, usb_data).unwrap(),
        vec![0xde, 0xad, 0xbe, 0xef],
    );
}

#[test]
fn parse_response_reads_a_compressed_operation_response() {
    let frame = protocol_primitives::fuji_framing::encode(&PtpIpPacket::OperationResponse(
        OperationResponse {
            code: 0x2001,
            transaction_id: 7,
            params: vec![0x2a],
        },
    ))
    .unwrap();
    let r = parse_response(PtpFraming::Compressed, frame).unwrap();
    assert_eq!(r.response_code, 0x2001);
    assert_eq!(r.txn, 7);
    assert_eq!(r.params, vec![0x2a]);

    // Truncated bytes → a decode error, not a panic.
    assert!(matches!(
        parse_response(PtpFraming::Standard, vec![0, 0]),
        Err(CodecError::Decode(_))
    ));
}

#[test]
fn parse_event_reads_the_event_container_and_ignores_non_events() {
    // USB/PIMA event container (type 4).
    let frame = protocol_primitives::usb_ptp::encode(&PtpIpPacket::Event(EventPacket {
        code: 0x4002,
        transaction_id: 0,
        params: vec![5],
    }))
    .unwrap();
    let got = parse_event(PtpFraming::Usb, frame)
        .unwrap()
        .expect("an event");
    assert_eq!(got.code, 0x4002);
    assert_eq!(got.params, vec![5]);

    // Standard PTP/IP event (packet-type 8) round-trips too.
    let std_frame = ptp_core::encode(&PtpIpPacket::Event(EventPacket {
        code: 0x4002,
        transaction_id: 3,
        params: vec![9],
    }))
    .unwrap();
    assert_eq!(
        parse_event(PtpFraming::Standard, std_frame)
            .unwrap()
            .unwrap()
            .code,
        0x4002,
    );

    // A response frame is not an event → None (not an error).
    let resp =
        protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationResponse(OperationResponse {
            code: 0x2001,
            transaction_id: 1,
            params: vec![],
        }))
        .unwrap();
    assert!(parse_event(PtpFraming::Usb, resp).unwrap().is_none());
}

#[test]
fn parse_object_info_decodes_the_generic_fields() {
    let oi = ObjectInfo {
        storage_id: 0x0001_0001,
        object_format: 0xb103, // RAF
        object_compressed_size: 4_289_912,
        image_pix_width: 8256,
        image_pix_height: 6192,
        filename: "DSCF1494.RAF".into(),
        ..Default::default()
    };
    let mut w = Writer::new();
    oi.encode(&mut w).unwrap();
    let got = parse_object_info(w.into_vec()).unwrap();
    assert_eq!(got.object_format, 0xb103);
    assert_eq!(got.object_compressed_size, 4_289_912);
    assert_eq!(got.image_pix_width, 8256);
    assert_eq!(got.filename, "DSCF1494.RAF");
}

#[test]
fn parse_device_prop_desc_decodes_value_and_enum_form() {
    let desc = DevicePropDesc {
        code: 0x5007,
        datatype: 0x0004, // UINT16
        get_set: 1,
        factory_default: PropValue::U16(400),
        current: PropValue::U16(560),
        form: PropForm::Enum(vec![PropValue::U16(280), PropValue::U16(560)]),
    };
    let mut w = Writer::new();
    desc.encode(&mut w).unwrap();
    let got = parse_device_prop_desc(w.into_vec()).unwrap();
    assert_eq!(got.code, 0x5007);
    assert_eq!(got.datatype, 0x0004);
    assert!(matches!(got.current, PtpValue::U16 { value: 560 }));
    match got.form {
        PtpPropForm::Enum { values } => {
            assert_eq!(values.len(), 2);
            assert!(matches!(values[0], PtpValue::U16 { value: 280 }));
        }
        other => panic!("expected an enum form, got {other:?}"),
    }
}

#[test]
fn app_descriptor_snapshot_preserves_observed_values_across_ffi() {
    let evidence = data("fuji/gfx100ii/evidence/app-descriptor-snapshots/2026-05-18-app-descriptor-snapshots-1.jsonl");
    let record = parse_observation_record(evidence.lines().nth(17).unwrap().to_owned()).unwrap();
    let ObservationValue::PtpTransaction { value } = record.value else {
        panic!("expected a descriptor transaction");
    };
    let response_data = value.response.unwrap().data.unwrap();
    assert_eq!(
        response_data.property_descriptor_list_selector.as_deref(),
        Some("0xd246")
    );
    let payload =
        camera_config::parse_hex_bytes(response_data.payload.inline_hex.as_deref().unwrap())
            .unwrap();
    let descriptors = parse_device_prop_desc_list(payload).unwrap();
    assert_eq!(
        descriptors
            .iter()
            .map(|descriptor| descriptor.code)
            .collect::<Vec<_>>(),
        [0x5005, 0xd001, 0xd02b, 0xd245, 0x5007, 0xd240, 0xd019, 0xd246]
    );
    let selector = &descriptors[7];
    assert!(matches!(selector.current, PtpValue::U8 { value: 1 }));
    let PtpPropForm::Enum { values } = &selector.form else {
        panic!("expected the captured D246 enum");
    };
    assert_eq!(
        values,
        &[PtpValue::U8 { value: 0 }, PtpValue::U8 { value: 0 }]
    );
    assert!(matches!(
        descriptors[5].current,
        PtpValue::U32 { value: 0x8000_7530 }
    ));
}

#[test]
fn parse_record_stream_preserves_member_types_and_absence() {
    let info = store()
        .property_payload(0xd212)
        .expect("D212 payload descriptor");

    let one_numeric =
        parse_record_stream(vec![0x01, 0x00, 0x41, 0xdf, 0x01, 0x00, 0x00, 0x00], info).unwrap();
    assert_eq!(
        one_numeric.records,
        vec![RecordStreamRecord {
            code: 0xdf41,
            value: PtpValue::U32 { value: 1 },
        }]
    );
    assert_eq!(record_stream_value(one_numeric, 0xd22f), None);

    let present_zero = parse_record_stream(
        vec![0x01, 0x00, 0x41, 0xdf, 0x00, 0x00, 0x00, 0x00],
        store()
            .property_payload(0xd212)
            .expect("D212 payload descriptor"),
    )
    .unwrap();
    assert_eq!(
        record_stream_value(present_zero, 0xdf41),
        Some(PtpValue::U32 { value: 0 })
    );

    let mixed = parse_record_stream(
        vec![
            0x04, 0x00, 0x00, 0xdf, 0x12, 0x00, 0x00, 0x00, 0x20, 0xd2, 0x01, 0x00, 0x00, 0x00,
            0x41, 0xdf, 0x01, 0x00, 0x00, 0x00, 0x2f, 0xd2, 0x01, 0x00, 0x00,
        ],
        store()
            .property_payload(0xd212)
            .expect("D212 payload descriptor"),
    )
    .unwrap();
    assert_eq!(
        record_stream_value(mixed.clone(), 0xdf41),
        Some(PtpValue::U32 { value: 1 })
    );
    assert_eq!(
        record_stream_value(mixed, 0xd22f),
        Some(PtpValue::Str {
            value: String::new()
        })
    );
}

#[test]
fn gfx100ii_d212_catalog_decodes_observed_exposure_bias_member() {
    for catalog in [store(), consolidated_store()] {
        let decoded = parse_record_stream(
            vec![
                0x03, 0x00, // count
                0x07, 0x50, 0x18, 0x01, 0x00, 0x00, // aperture F2.8
                0x10, 0x50, 0x00, 0x00, 0x00, 0x00, // exposure bias 0
                0x2a, 0xd0, 0x80, 0x0c, 0x00, 0x00, // ISO 3200
            ],
            catalog
                .property_payload(0xd212)
                .expect("D212 payload descriptor"),
        )
        .expect("device-observed D212 payload decodes");

        assert_eq!(decoded.records.len(), 3);
        assert!(decoded.diagnostics.is_empty());
        assert_eq!(
            record_stream_value(decoded, 0x5010),
            Some(PtpValue::I16 { value: 0 })
        );
    }
}

#[test]
fn gfx100ii_d212_catalog_decodes_negative_exposure_bias_as_zero_extended_i16() {
    for catalog in [store(), consolidated_store()] {
        // Firmware 2.51 GFX100 II wire bytes for 0x5010 = -333 (-1/3 EV):
        // zero-extended 16-bit two's complement 0x0000FEB3 (b3 fe 00 00).
        let decoded = parse_record_stream(
            vec![
                0x01, 0x00, // count
                0x10, 0x50, 0xb3, 0xfe, 0x00, 0x00, // exposure bias -333 milliEV
            ],
            catalog
                .property_payload(0xd212)
                .expect("D212 payload descriptor"),
        )
        .expect("negative exposure bias decodes");

        assert!(decoded.diagnostics.is_empty());
        assert_eq!(
            record_stream_value(decoded, 0x5010),
            Some(PtpValue::I16 { value: -333 })
        );

        // Sign-extended upper bytes (0xFFFFFEB3) must fail loud instead of
        // being accepted as zero-extended i16.
        assert!(parse_record_stream(
            vec![0x01, 0x00, 0x10, 0x50, 0xb3, 0xfe, 0xff, 0xff],
            catalog
                .property_payload(0xd212)
                .expect("D212 payload descriptor"),
        )
        .is_err());
    }
}

#[test]
fn parse_record_stream_decodes_sign_extended_signed_member() {
    let info = PayloadInfo {
        form: PayloadForm::RecordStream,
        count_width: Some(2),
        record: Some(RecordLayoutInfo {
            code_width: 2,
            value_width: 4,
        }),
        members: vec![RecordMemberInfo {
            code: 0x5010,
            encoding: RecordValueEncodingInfo::Signed { width: 4 },
        }],
    };
    let decoded = parse_record_stream(vec![0x01, 0x00, 0x10, 0x50, 0xb3, 0xfe, 0xff, 0xff], info)
        .expect("sign-extended i32 decodes");
    assert_eq!(
        record_stream_value(decoded, 0x5010),
        Some(PtpValue::I32 { value: -333 })
    );
}

#[test]
fn parse_record_stream_skips_undeclared_fixed_member() {
    let source = store()
        .property_payload(0xd212)
        .expect("source D212 payload descriptor");
    let consolidated = consolidated_store()
        .property_payload(0xd212)
        .expect("consolidated D212 payload descriptor");
    assert!(source.members.iter().all(|member| member.code != 0x5fff));
    assert!(consolidated
        .members
        .iter()
        .all(|member| member.code != 0x5fff));

    let decoded = parse_record_stream(
        vec![
            0x03, 0x00, // count
            0x07, 0x50, 0x18, 0x01, 0x00, 0x00, // aperture F2.8
            0xff, 0x5f, 0xef, 0xbe, 0xad, 0xde, // undeclared fixed member
            0x2a, 0xd0, 0x80, 0x0c, 0x00, 0x00, // ISO 3200
        ],
        source,
    )
    .expect("fixed-width catalog drift is tolerated");

    assert_eq!(
        decoded.records,
        vec![
            RecordStreamRecord {
                code: 0x5007,
                value: PtpValue::U32 { value: 280 },
            },
            RecordStreamRecord {
                code: 0xd02a,
                value: PtpValue::U32 { value: 3200 },
            },
        ]
    );
    assert_eq!(
        decoded.diagnostics,
        vec![RecordStreamDiagnostic::SkippedUndeclaredMember {
            code: 0x5fff,
            value: 0xdead_beef,
        }]
    );
}

#[test]
fn parse_record_stream_tolerates_drift_in_complete_mixed_snapshot() {
    for catalog in [store(), consolidated_store()] {
        let info = catalog
            .property_payload(0xd212)
            .expect("D212 payload descriptor");
        assert!(info.members.iter().all(|member| member.code != 0x5fff));

        let decoded = parse_record_stream(
            vec![
                0x04, 0x00, // count
                0xff, 0x5f, 0x12, 0x00, 0x00, 0x00, // captured DF00 record, code swapped
                0x20, 0xd2, 0x01, 0x00, 0x00, 0x00, // captured D220 record
                0x41, 0xdf, 0x01, 0x00, 0x00, 0x00, // captured DF41 record
                0x2f, 0xd2, 0x01, 0x00, 0x00, // captured empty D22F PTP string
            ],
            info,
        )
        .expect("declaration-driven walk reaches the exact payload end");

        assert_eq!(
            decoded.records,
            vec![
                RecordStreamRecord {
                    code: 0xd220,
                    value: PtpValue::U32 { value: 1 },
                },
                RecordStreamRecord {
                    code: 0xdf41,
                    value: PtpValue::U32 { value: 1 },
                },
                RecordStreamRecord {
                    code: 0xd22f,
                    value: PtpValue::Str {
                        value: String::new(),
                    },
                },
            ]
        );
        assert_eq!(
            decoded.diagnostics,
            vec![RecordStreamDiagnostic::SkippedUndeclaredMember {
                code: 0x5fff,
                value: 0x12,
            }]
        );
    }
}

#[test]
fn parse_record_stream_honors_declared_widths_with_d212_defaults() {
    // Omitted widths use the schema defaults from
    // camera_config::Payload::record_widths (#161).
    let defaults = PayloadInfo {
        form: PayloadForm::RecordStream,
        count_width: None,
        record: None,
        members: vec![RecordMemberInfo {
            code: 0x5007,
            encoding: RecordValueEncodingInfo::Fixed { width: 4 },
        }],
    };
    let cc_defaults = camera_config::Payload {
        form: camera_config::PayloadForm::RecordStream,
        count_width: None,
        record: None,
        members: vec![],
    }
    .record_widths();
    assert_eq!(cc_defaults, (2, 2, 4), "schema defaults are the D212 shape");
    let d212 = protocol_primitives::quirk::record_stream(
        &[(0x5007, 280)],
        &protocol_primitives::quirk::RecordStreamLayout::D212,
    )
    .unwrap();
    let via_defaults = parse_record_stream(d212, defaults).unwrap();
    assert_eq!(via_defaults.records.len(), 1);
    assert_eq!(
        (
            via_defaults.records[0].code,
            via_defaults.records[0].value.clone()
        ),
        (0x5007, PtpValue::U32 { value: 280 })
    );

    // Declared non-default widths reframe the parse: u8 count, u8 code, u16 value.
    let tight = PayloadInfo {
        form: PayloadForm::RecordStream,
        count_width: Some(1),
        record: Some(RecordLayoutInfo {
            code_width: 1,
            value_width: 2,
        }),
        members: vec![
            RecordMemberInfo {
                code: 0x07,
                encoding: RecordValueEncodingInfo::Fixed { width: 2 },
            },
            RecordMemberInfo {
                code: 0x09,
                encoding: RecordValueEncodingInfo::Fixed { width: 2 },
            },
        ],
    };
    let layout = protocol_primitives::quirk::RecordStreamLayout::new(1, 1, 2).unwrap();
    let bytes =
        protocol_primitives::quirk::record_stream(&[(0x07, 280), (0x09, 1)], &layout).unwrap();
    let ls = parse_record_stream(bytes, tight).unwrap();
    assert_eq!(ls.records.len(), 2);
    assert_eq!(
        (ls.records[0].code, ls.records[0].value.clone()),
        (0x07, PtpValue::U32 { value: 280 })
    );

    // Widths the codec can't honor are a loud decode error, not a misread.
    let bad = PayloadInfo {
        form: PayloadForm::RecordStream,
        count_width: Some(3),
        record: None,
        members: vec![],
    };
    assert!(parse_record_stream(vec![0, 0], bad).is_err());
}

#[test]
fn parse_object_handle_list_decodes_a_u32_array() {
    let mut w = Writer::new();
    w.ptp_array(&[7u32, 9, 11], |w, v| w.u32(*v));
    assert_eq!(
        parse_object_handle_list(w.into_vec()).unwrap(),
        vec![7, 9, 11]
    );
}

#[test]
fn socket_bindings_and_transport_close_surface_through_ffi() {
    let s = store();
    // Resolved ports keyed by role — the app binds by role, not Fuji offsets (#140).
    assert_eq!(
        s.port_for_role("app".into(), SocketRole::Command),
        Some(55740)
    );
    assert_eq!(
        s.port_for_role("app".into(), SocketRole::Event),
        Some(55741)
    );
    assert_eq!(
        s.port_for_role("app".into(), SocketRole::LiveView),
        Some(55742)
    );
    // socket_bindings lists the three roles in command → event → live-view order.
    let binds = s.socket_bindings("app".into());
    assert_eq!(binds.len(), 3);
    assert_eq!(binds[0].role, SocketRole::Command);
    assert_eq!(binds[0].port, 55740);
    assert!(binds[0].available_after.is_none());
    assert!(matches!(
        binds[1].available_after,
        Some(SocketAvailabilityInfo::Operation { operation: 0x101c })
    ));
    assert_eq!(binds[2].role, SocketRole::LiveView);
    assert!(matches!(
        binds[2].available_after,
        Some(SocketAvailabilityInfo::Operation { operation: 0x101c })
    ));

    // wireless-tether binds only a command socket (PCSS DSPORT 15740); poll-based
    // delivery means no event/live-view socket.
    assert_eq!(
        s.port_for_role("wireless-tether".into(), SocketRole::Command),
        Some(15740)
    );
    assert_eq!(
        s.port_for_role("wireless-tether".into(), SocketRole::Event),
        None
    );
    assert_eq!(s.socket_bindings("wireless-tether".into()).len(), 1);

    // Transport-close resolves the named sentinel through manifest data.
    let tc = s
        .transport_close("app".into())
        .expect("transport-close query succeeds")
        .expect("app declares a transport-close");
    assert_eq!(tc.packet, vec![0x08, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(
        tc.when.as_deref(),
        Some("before-image-transfer-reestablishment")
    );
    // A connection without one → Ok(None).
    assert!(s
        .transport_close("wireless-tether".into())
        .expect("transport-close query succeeds")
        .is_none());
}

#[test]
fn transport_close_reports_bad_sentinel_data() {
    let missing = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
connections:
  app:
    transportClose: { sentinel: missing }
"#
        .into(),
        None,
    )
    .expect("manifest loads");
    assert!(matches!(
        missing.transport_close("app".into()),
        Err(TransportCloseError::UnknownSentinel(_))
    ));

    let malformed = ConfigStore::from_bundle(
        r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TM1 }
sentinels:
  bad: { bytes: "0xz" }
connections:
  app:
    transportClose: { sentinel: bad }
"#
        .into(),
        None,
    )
    .expect("manifest loads");
    assert!(matches!(
        malformed.transport_close("app".into()),
        Err(TransportCloseError::InvalidSentinelBytes(_))
    ));
}

#[test]
fn parse_data_phase_decodes_a_compressed_single_frame() {
    // The wireless-tether/reference app compressed channel delivers a whole data phase in
    // one type-2 frame — no StartData/Data/EndData. Byte-exact golden from
    // 2026-06-02-pcss-ptpip-fuji-original.pcapng: Data(0x1015) tid 2, value 5.
    let golden = vec![
        0x0e, 0, 0, 0, // length 14
        0x02, 0x00, // type 2 = Data
        0x15, 0x10, // opcode 0x1015 echoed in the code field
        0x02, 0, 0, 0, // tid 2
        0x05, 0x00, // payload: u16 value 5
    ];
    // build_data reproduces the captured frame byte-for-byte.
    assert_eq!(
        build_data(PtpFraming::Compressed, 0x1015, 2, vec![0x05, 0x00]).unwrap(),
        golden,
    );
    // parse_data_phase yields the entire payload in one Data frame — the app used
    // to crash waiting for an EndData / type-12 that never arrives.
    let d = parse_data_phase(PtpFraming::Compressed, golden).unwrap();
    assert_eq!(d.kind, DataPhaseKind::Data);
    assert_eq!(d.txn, 2);
    assert_eq!(d.payload, vec![0x05, 0x00]);
    assert_eq!(d.total_length, None);

    // A large transfer is still a single frame: on the wire a full GetObject(0x1009)
    // arrives as one 14.5 MB type-2 Data frame. A stand-in payload round-trips whole.
    let big = vec![0xabu8; 4096];
    let frame = build_data(PtpFraming::Compressed, 0x1009, 99, big.clone()).unwrap();
    let bd = parse_data_phase(PtpFraming::Compressed, frame).unwrap();
    assert_eq!(bd.kind, DataPhaseKind::Data);
    assert_eq!(bd.payload, big);
}

#[test]
fn connection_wire_framing_is_declared_in_the_manifest() {
    let s = store();
    let app = s
        .connections(Platform::Macos)
        .into_iter()
        .find(|c| c.id == "app")
        .expect("app connection");
    // The app reads framing from data — it never maps kind→framing itself (#133).
    assert!(matches!(app.command_framing, Some(PtpFraming::Compressed)));
    // Command vs event framing differ: the event socket is a PIMA type-4 container.
    assert!(matches!(app.event_framing, Some(PtpFraming::Usb)));
    // The manifest-declared command framing drives the codec: byte-exact compressed frame.
    assert_eq!(
        build_command(app.command_framing.unwrap(), 0x1002, 1, vec![1]).unwrap(),
        vec![0x10, 0, 0, 0, 0x01, 0x00, 0x02, 0x10, 0x01, 0, 0, 0, 0x01, 0, 0, 0],
    );

    // wireless-tether's command/data channel is compressed too (single type-2 data
    // frame); its poll-based delivery means no event socket, so no event framing.
    let wt = s
        .connections(Platform::Macos)
        .into_iter()
        .find(|c| c.id == "wireless-tether")
        .expect("wireless-tether connection");
    assert!(matches!(wt.command_framing, Some(PtpFraming::Compressed)));
    assert!(wt.event_framing.is_none());
}

#[test]
fn failure_conditions_load_through_the_ffi_store_without_an_ffi_type() {
    // MANIFEST_SCHEMA §11.33: the executor reads the rules from the loaded
    // manifest, so the action record keeps its shape and no FFI type carries
    // them. Both shipped GFX100 II manifests declare the empty slot rule on
    // the two actions that run the image-import prime retry.
    for yaml in [
        data("fuji/gfx100ii/gfx100ii.yaml"),
        data("fuji/gfx100ii/gfx100ii.consolidated.yaml"),
    ] {
        let manifest = camera_config::CameraManifest::from_yaml(&yaml).expect("manifest loads");
        for verb in [
            camera_config::ActionVerb::EnumerateObjects,
            camera_config::ActionVerb::ImportObjects,
        ] {
            let initiator = manifest
                .action("app", verb)
                .and_then(|action| action.initiator.as_ref())
                .unwrap_or_else(|| panic!("app {verb:?} initiator"));
            let rule = initiator
                .failure_condition(0x9050, 0x2019)
                .unwrap_or_else(|| panic!("{verb:?} empty slot rule"));
            assert_eq!(rule.condition.name(), "mediaSlotUnavailable");
            assert_eq!(rule.context.get("slot").map(String::as_str), Some("1"));
            assert_eq!(initiator.failure_conditions.len(), 1);
        }
    }
    for store in [store(), consolidated_store()] {
        let action = store
            .action("app".into(), ActionVerb::EnumerateObjects)
            .expect("app.actions.enumerateObjects");
        assert_eq!(action.initiator.expect("initiator").steps.len(), 3);
    }
}

#[test]
fn malformed_failure_condition_is_a_load_error_at_the_ffi_boundary() {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let body = original.replacen("context: { slot: \"1\" }", "context: { slot: \"0\" }", 1);
    assert_ne!(body, original, "failure condition anchor missing");
    let Err(error) = ConfigStore::from_bundle(body, Some(data("fuji/fuji.yaml"))) else {
        panic!("malformed slot rejects the bundle");
    };
    assert!(
        error.to_string().contains("failureConditions[0]"),
        "{error}"
    );
}

#[test]
fn xa7_record_member_captures_and_dispositions_cross_the_ffi_boundary() {
    let store = ConfigStore::from_bundle(data("fuji/xa7/xa7.yaml"), Some(data("fuji/fuji.yaml")))
        .expect("X-A7 bundle loads");

    for mode in ["photo-receiver", "photo-viewer", "gps-assist"] {
        let entry = store
            .mode_entry("legacy-app".into(), None, mode.into())
            .unwrap_or_else(|| panic!("missing X-A7 entry for {mode}"));
        let steps = ptp_steps(&entry);
        let EntryStep::GetProp {
            prop, ref captures, ..
        } = steps[0]
        else {
            panic!("expected GetProp step 0 for {mode}");
        };
        assert_eq!(prop, 0xd212, "{mode}");
        assert_eq!(captures.len(), 1, "{mode}");
        assert_eq!(captures[0].bind, "cameraFunctionMode", "{mode}");
        assert!(
            matches!(
                captures[0].source,
                CaptureSourceInfo::RecordMember { member: 0xdf00 }
            ),
            "unexpected capture source for {mode}: {:?}",
            captures[0].source
        );
    }

    let props = store.properties();
    let df00 = props.iter().find(|p| p.code == 0xdf00).expect("0xdf00");
    assert!(df00.dispositions.iter().any(|d| {
        d.disposition == PropertyDispositionKind::DirectReadRefused
            && d.response_code == Some(0x2007)
            && d.connections == ["legacy-app"]
    }));
    for code in [0xdf00, 0xdf01, 0xdf22, 0xdf24] {
        let prop = props
            .iter()
            .find(|p| p.code == code)
            .unwrap_or_else(|| panic!("missing 0x{code:04x}"));
        assert!(
            prop.dispositions.iter().any(|d| {
                d.disposition == PropertyDispositionKind::DescriptorUnsupported
                    && d.response_code.is_none()
                    && d.connections == ["legacy-app"]
            }),
            "missing DescriptorUnsupported on 0x{code:04x}"
        );
        assert!(
            store.descriptor_unsupported("legacy-app".into(), None, code, vec![]),
            "descriptor_unsupported should match legacy-app on 0x{code:04x}"
        );
        assert!(
            !store.descriptor_unsupported("usb".into(), None, code, vec![]),
            "descriptor_unsupported should not match usb on 0x{code:04x}"
        );
    }
    assert!(!store.descriptor_unsupported("legacy-app".into(), None, 0xffff, vec![]));
}

#[test]
fn step_timeout_ms_crosses_ffi_on_wire_op_variants_and_xa7_manifest() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: TimeoutSeam }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
operations:
  "0x1001": { name: GetDeviceInfo, owner: standard-ptp }
modes:
  active: { capabilities: [] }
connections:
  app:
    kind: ptpip
    commandFraming: standard
    modes: [active]
    entries:
      - to: active
        steps:
          - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
          - { getProp: "0xdf01", timeoutMs: 15000 }
          - { sendOp: "0x1001", timeoutMs: 45000 }
          - { setProp: "0xdf01", value: 7 }
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");
    let entry = store
        .mode_entry("app".into(), None, "active".into())
        .expect("active mode entry");
    let steps = ptp_steps(&entry);
    assert_eq!(steps.len(), 4);
    assert!(matches!(
        &steps[0],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 9,
            tolerant: false,
            timeout_ms: Some(30_000),
        }
    ));
    assert!(matches!(
        &steps[1],
        EntryStep::GetProp {
            prop: 0xdf01,
            tolerant: false,
            timeout_ms: Some(15_000),
            ..
        }
    ));
    assert!(matches!(
        &steps[2],
        EntryStep::SendOp {
            op: 0x1001,
            repeat: 1,
            tolerant: false,
            timeout_ms: Some(45_000),
            ..
        }
    ));
    assert!(matches!(
        &steps[3],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 7,
            tolerant: false,
            timeout_ms: None,
        }
    ));

    let xa7 = ConfigStore::from_bundle(data("fuji/xa7/xa7.yaml"), Some(data("fuji/fuji.yaml")))
        .expect("X-A7 bundle loads");
    let remote_shooting = xa7
        .mode_entry("legacy-app".into(), None, "remote-shooting".into())
        .expect("remote-shooting entry");
    assert!(matches!(
        &ptp_steps(&remote_shooting)[0],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 5,
            timeout_ms: Some(30_000),
            ..
        }
    ));
    let cleanup = xa7
        .mode_entry("legacy-app".into(), None, "mode-mismatch-cleanup".into())
        .expect("mode-mismatch-cleanup entry");
    assert!(matches!(
        &ptp_steps(&cleanup)[0],
        EntryStep::SetProp {
            prop: 0xdf01,
            value: 7,
            timeout_ms: None,
            ..
        }
    ));
}

#[test]
fn direct_write_refused_crosses_ffi_and_gfx100ii_df41_exposes_200a() {
    let synthetic = ConfigStore::from_bundle(
        r#"schema: camera-config/v1
camera: { manufacturer: Test, model: WriteRefusalSeam }
connections:
  app: {}
modes:
  reserved-photo-receive: {}
properties:
  "0xdf41":
    name: reservedPhotoObjectCount
    type: u32
    access: readOnly
    dispositions:
      - disposition: directWriteRefused
        responseCode: "0x200a"
        connections: [app]
        modes: [reserved-photo-receive]
"#
        .into(),
        None,
    )
    .expect("synthetic manifest loads");

    let synthetic_df41 = synthetic
        .properties()
        .into_iter()
        .find(|p| p.code == 0xdf41)
        .expect("synthetic 0xdf41");
    assert!(synthetic_df41.dispositions.iter().any(|d| {
        d.disposition == PropertyDispositionKind::DirectWriteRefused
            && d.response_code == Some(0x200a)
            && d.connections == ["app"]
            && d.modes == ["reserved-photo-receive"]
    }));

    for gfx in [store(), consolidated_store()] {
        let df41 = gfx
            .properties()
            .into_iter()
            .find(|p| p.code == 0xdf41)
            .expect("GFX100 II 0xdf41");
        assert!(df41.dispositions.iter().any(|d| {
            d.disposition == PropertyDispositionKind::DirectWriteRefused
                && d.response_code == Some(0x200a)
                && d.connections == ["app"]
                && d.evidence == ["docAppFw251"]
        }));
    }
}
