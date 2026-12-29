use camera_config::{
    CameraManifest, OperationDisposition, PropView, PropertyDisposition, PropertyDispositionKind,
    Severity,
};

fn manifest_with_scope(scope: &str) -> CameraManifest {
    // These records are synthetic validation fixtures.
    CameraManifest::from_yaml(&format!(
        r#"
schema: camera-config/v1
camera: {{ manufacturer: Test, model: Dispositions, firmware: "1" }}
evidence:
  fixture: {{ kind: doc, path: "synthetic-fixture" }}
connections:
  usb: {{}}
modes:
  shooting/stills/manual: {{}}
properties:
  "0x500A": {{ name: focusMode, type: u16 }}
  "0x5010":
    name: exposureBias
    type: i16
    dispositions:
      - disposition: valueless
      - disposition: valueless
        {scope}
operations:
  "0x9026":
    name: afLock
    dispositions:
      - disposition: silentRefusal
      - disposition: silentRefusal
        {scope}
"#
    ))
    .expect("disposition lints do not prevent loading")
}

fn messages_for_both_owners(manifest: &CameraManifest, expected: &[&str]) {
    let lints = manifest.validate();
    assert_eq!(lints.len(), expected.len() * 2, "{lints:?}");
    assert!(lints.iter().all(|lint| lint.severity == Severity::Warning));
    for owner in ["property 0x5010", "operation 0x9026"] {
        for message in expected {
            let expected = format!("{owner} disposition 1 {message}");
            assert!(
                lints.iter().any(|lint| lint.message == expected),
                "missing {expected:?} in {lints:?}"
            );
        }
    }
}

#[test]
fn disposition_scope_warnings_identify_owner_and_index() {
    let manifest = manifest_with_scope(
        "connections: [usb, usb-ptp]\n        modes: [shooting/stills, shooting/still, shooting/stills/manual/child]",
    );
    messages_for_both_owners(
        &manifest,
        &[
            "references unknown connection 'usb-ptp'",
            "mode scope 'shooting/still' matches no declared mode",
            "mode scope 'shooting/stills/manual/child' matches no declared mode",
        ],
    );
}

#[test]
fn disposition_predicate_warnings_visit_every_nested_leaf() {
    let manifest = manifest_with_scope(
        r#"when:
          all:
            - { prop: "0xzz", eq: 1 }
            - any:
                - { prop: "0x500a", eq: 1 }
                - { prop: "0xffff", eq: 1 }
                - not: { prop: "0xfffe", eq: 1 }"#,
    );
    messages_for_both_owners(
        &manifest,
        &[
            "when property '0xzz' is not a hex property code",
            "when references unknown property '0xffff'",
            "when references unknown property '0xfffe'",
        ],
    );
}

#[test]
fn disposition_evidence_uses_the_manifest_evidence_lint() {
    let manifest = manifest_with_scope("evidence: [fixture, missing]");
    messages_for_both_owners(
        &manifest,
        &["references evidence id 'missing' which is not defined in this manifest (provenance may live in a private repo)"],
    );
}

#[test]
fn valid_disposition_scopes_match_runtime_semantics() {
    for mode in ["shooting", "shooting/stills", "shooting/stills/manual"] {
        for property in ["0x500a", "0X500A", "500a"] {
            let mut manifest = manifest_with_scope(&format!(
                "connections: [usb]\n        modes: [{mode}]\n        evidence: [fixture]\n        when: {{ not: {{ not: {{ prop: \"{property}\", eq: 1 }} }} }}"
            ));
            assert!(manifest.validate().is_empty(), "{mode}, {property}");
            manifest
                .properties
                .get_mut("0x5010")
                .unwrap()
                .dispositions
                .remove(0);
            manifest
                .operations
                .get_mut("0x9026")
                .unwrap()
                .dispositions
                .remove(0);
            let observed = PropView::new().with(0x500a, 1);
            assert!(manifest.properties["0x5010"].is_valueless(
                "usb",
                Some("shooting/stills/manual"),
                &observed
            ));
            assert!(manifest.operations["0x9026"].is_silent_refusal(
                "usb",
                Some("shooting/stills/manual"),
                &observed
            ));
            assert!(!manifest.properties["0x5010"].is_valueless(
                "usb",
                Some("shootingExtra/stills/manual"),
                &observed
            ));
            assert!(!manifest.operations["0x9026"].is_silent_refusal("usb", None, &observed));
        }
    }
    // Unscoped legacy entries also remain valid with no declared scopes.
    let mut unscoped = manifest_with_scope("evidence: []");
    unscoped.connections.clear();
    unscoped.modes.clear();
    assert!(unscoped.validate().is_empty());
}

#[test]
fn disposition_evidence_defaults_empty_and_is_omitted_when_empty() {
    let property: PropertyDisposition = serde_yaml::from_str("disposition: valueless").unwrap();
    let operation: OperationDisposition =
        serde_yaml::from_str("disposition: silentRefusal").unwrap();
    assert!(property.evidence.is_empty());
    assert!(operation.evidence.is_empty());
    assert!(!serde_yaml::to_string(&property)
        .unwrap()
        .contains("evidence:"));
    assert!(!serde_yaml::to_string(&operation)
        .unwrap()
        .contains("evidence:"));
}

#[test]
fn disposition_evidence_round_trips_through_manifest_yaml() {
    let manifest = manifest_with_scope("evidence: [fixture, second]");
    let reloaded = CameraManifest::from_yaml(&manifest.to_yaml().unwrap()).unwrap();
    let original_property = &manifest.properties["0x5010"].dispositions;
    let original_operation = &manifest.operations["0x9026"].dispositions;
    assert_eq!(
        reloaded.properties["0x5010"].dispositions,
        *original_property
    );
    assert_eq!(
        reloaded.operations["0x9026"].dispositions,
        *original_operation
    );
    assert_eq!(original_property[1].evidence, ["fixture", "second"]);
    assert_eq!(original_operation[1].evidence, ["fixture", "second"]);
}

#[test]
fn descriptor_unsupported_and_direct_read_refused_validate_and_query() {
    let manifest = CameraManifest::from_yaml(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Dispositions, firmware: "1" }
connections:
  legacy-app: {}
  usb: {}
properties:
  "0xdf00":
    name: cameraFunctionMode
    type: u16
    dispositions:
      - disposition: directReadRefused
        responseCode: "0x2007"
        connections: [legacy-app]
      - disposition: descriptorUnsupported
        connections: [legacy-app]
"#,
    )
    .expect("valid directReadRefused and descriptorUnsupported dispositions load");

    let prop = &manifest.properties["0xdf00"];
    let empty = PropView::new();
    assert!(prop.is_descriptor_unsupported("legacy-app", None, &empty));
    assert!(!prop.is_descriptor_unsupported("usb", None, &empty));
    assert_eq!(
        prop.direct_read_refusal_code("legacy-app", None, &empty),
        Some(0x2007)
    );
    assert_eq!(prop.direct_read_refusal_code("usb", None, &empty), None);

    let reloaded = CameraManifest::from_yaml(&manifest.to_yaml().unwrap()).unwrap();
    assert_eq!(
        reloaded.properties["0xdf00"].dispositions,
        prop.dispositions
    );
}

#[test]
fn direct_write_refused_validates_roundtrips_and_queries() {
    let manifest = CameraManifest::from_yaml(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Dispositions, firmware: "1" }
connections:
  app: {}
  usb: {}
modes:
  reserved-photo-receive: {}
  shooting/stills: {}
properties:
  "0x500e": { name: exposureProgram, type: u16 }
  "0xdf41":
    name: reservedPhotoObjectCount
    type: u32
    access: readOnly
    dispositions:
      - disposition: directWriteRefused
        responseCode: "0x200a"
        connections: [app]
        modes: [reserved-photo-receive]
      - disposition: directWriteRefused
        responseCode: "0x2007"
        connections: [app]
        when: { prop: "0x500e", eq: 4 }
"#,
    )
    .expect("valid directWriteRefused dispositions load");

    let prop = &manifest.properties["0xdf41"];
    let empty = PropView::new();
    let mode_s = PropView::new().with(0x500e, 4);

    // First matching entry in declaration order wins when both match.
    assert_eq!(
        prop.direct_write_refusal_code("app", Some("reserved-photo-receive"), &mode_s),
        Some(0x200a)
    );
    // Mode-scoped entry does not match shooting/stills; predicate-scoped entry does.
    assert_eq!(
        prop.direct_write_refusal_code("app", Some("shooting/stills"), &mode_s),
        Some(0x2007)
    );
    assert_eq!(
        prop.direct_write_refusal_code("app", Some("shooting/stills"), &empty),
        None
    );
    // Non-matching connection returns None.
    assert_eq!(
        prop.direct_write_refusal_code("usb", Some("reserved-photo-receive"), &mode_s),
        None
    );

    let reloaded = CameraManifest::from_yaml(&manifest.to_yaml().unwrap()).unwrap();
    assert_eq!(
        reloaded.properties["0xdf41"].dispositions,
        prop.dispositions
    );
}

#[test]
fn descriptor_empty_payload_validates_roundtrips_and_queries() {
    let manifest = CameraManifest::from_yaml(
        r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Dispositions, firmware: "1" }
connections:
  app: {}
  legacy-app: {}
  usb: {}
properties:
  "0xd240":
    name: shutterSpeedEx
    type: u32
    dispositions:
      - disposition: descriptorEmptyPayload
        connections: [app]
      - disposition: descriptorUnsupported
        connections: [legacy-app]
  "0xd241":
    name: orderedPrecedence
    type: u32
    dispositions:
      - disposition: descriptorEmptyPayload
        connections: [app]
      - disposition: descriptorUnsupported
"#,
    )
    .expect("descriptorEmptyPayload disposition loads");

    let empty = PropView::new();
    let prop = &manifest.properties["0xd240"];
    assert_eq!(
        prop.descriptor_disposition("app", None, &empty),
        Some(PropertyDispositionKind::DescriptorEmptyPayload)
    );
    assert!(prop.is_descriptor_unsupported("app", None, &empty));
    assert!(prop.is_descriptor_empty_payload("app", None, &empty));

    assert_eq!(
        prop.descriptor_disposition("legacy-app", None, &empty),
        Some(PropertyDispositionKind::DescriptorUnsupported)
    );
    assert!(prop.is_descriptor_unsupported("legacy-app", None, &empty));
    assert!(!prop.is_descriptor_empty_payload("legacy-app", None, &empty));

    assert_eq!(prop.descriptor_disposition("usb", None, &empty), None);
    assert!(!prop.is_descriptor_unsupported("usb", None, &empty));
    assert!(!prop.is_descriptor_empty_payload("usb", None, &empty));

    // When multiple descriptor dispositions match, declaration order wins.
    let ordered = &manifest.properties["0xd241"];
    assert_eq!(
        ordered.descriptor_disposition("app", None, &empty),
        Some(PropertyDispositionKind::DescriptorEmptyPayload)
    );
    assert!(ordered.is_descriptor_empty_payload("app", None, &empty));
    assert_eq!(
        ordered.descriptor_disposition("usb", None, &empty),
        Some(PropertyDispositionKind::DescriptorUnsupported)
    );
    assert!(!ordered.is_descriptor_empty_payload("usb", None, &empty));

    let reloaded = CameraManifest::from_yaml(&manifest.to_yaml().unwrap()).unwrap();
    assert_eq!(
        reloaded.properties["0xd240"].dispositions,
        prop.dispositions
    );
}

#[test]
fn property_disposition_response_code_contract_is_enforced_at_load() {
    let cases = [
        (
            "disposition: directReadRefused",
            "directReadRefused requires responseCode",
        ),
        (
            "disposition: directReadRefused\n        responseCode: \"0xzzzz\"",
            "not a hex response code",
        ),
        (
            "disposition: directReadRefused\n        responseCode: \"0x1015\"",
            "not a PTP response code",
        ),
        (
            "disposition: directReadRefused\n        responseCode: \"0x2001\"",
            "must not be 0x2001",
        ),
        (
            "disposition: directWriteRefused",
            "directWriteRefused requires responseCode",
        ),
        (
            "disposition: directWriteRefused\n        responseCode: \"0xzzzz\"",
            "not a hex response code",
        ),
        (
            "disposition: directWriteRefused\n        responseCode: \"0x1016\"",
            "not a PTP response code",
        ),
        (
            "disposition: directWriteRefused\n        responseCode: \"0x2001\"",
            "must not be 0x2001",
        ),
        (
            "disposition: valueless\n        responseCode: \"0x2007\"",
            "valid only for directReadRefused or directWriteRefused",
        ),
        (
            "disposition: silentRefusal\n        responseCode: \"0x2007\"",
            "valid only for directReadRefused or directWriteRefused",
        ),
        (
            "disposition: descriptorUnsupported\n        responseCode: \"0x2007\"",
            "valid only for directReadRefused or directWriteRefused",
        ),
        (
            "disposition: descriptorEmptyPayload\n        responseCode: \"0x2007\"",
            "valid only for directReadRefused or directWriteRefused",
        ),
    ];

    for (entry, expected) in cases {
        let yaml = format!(
            r#"
schema: camera-config/v1
camera: {{ manufacturer: Test, model: Dispositions, firmware: "1" }}
properties:
  "0xdf00":
    name: cameraFunctionMode
    type: u16
    dispositions:
      - {entry}
"#
        );
        let error = CameraManifest::from_yaml(&yaml)
            .expect_err(&format!("expected contract error for {entry}"))
            .to_string();
        assert!(
            error.contains(expected),
            "case {entry:?}: expected {expected:?} in {error:?}"
        );
    }
}

#[test]
fn record_member_capture_contract_accepts_numeric_members_and_rejects_invalid_shapes() {
    let valid = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: RecordMember, firmware: "1" }
properties:
  "0xdf00": { name: cameraFunctionMode, type: u16 }
  "0x5010": { name: exposureBias, type: i16 }
  "0xd22f": { name: cardLabel, type: str }
  "0xd212":
    name: liveStatus
    type: u8a
    payload:
      form: recordStream
      members:
        - { code: "0xdf00", encoding: { kind: fixed, width: 4 } }
        - { code: "0x5010", encoding: { kind: signed, width: 4 } }
        - { code: "0xd22f", encoding: { kind: ptpString }, simulatorValue: "A" }
connections:
  legacy-app:
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - getProp: "0xd212"
            captures:
              - { bind: mode, as: recordMember, member: "0XDF00" }
              - { bind: bias, as: recordMember, member: "0x5010" }
modes:
  viewer: {}
"#;
    CameraManifest::from_yaml(valid).expect("valid numeric recordMember captures load");

    let wrap = |step_yaml: &str| {
        format!(
            r#"
schema: camera-config/v1
camera: {{ manufacturer: Test, model: RecordMember, firmware: "1" }}
properties:
  "0xdf00": {{ name: cameraFunctionMode, type: u16 }}
  "0xd22f": {{ name: cardLabel, type: str }}
  "0xd212":
    name: liveStatus
    type: u8a
    payload:
      form: recordStream
      members:
        - {{ code: "0xdf00", encoding: {{ kind: fixed, width: 4 }} }}
        - {{ code: "0xd22f", encoding: {{ kind: ptpString }}, simulatorValue: "A" }}
connections:
  legacy-app:
    modes: [viewer]
    entries:
      - to: viewer
        steps:
{step_yaml}
modes:
  viewer: {{}}
"#
        )
    };

    let invalid_cases = [
        (
            r#"          - sendOp: "0x1015"
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "recordMember capture requires getProp",
        ),
        (
            r#"          - readEcho: "0xd212"
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "recordMember capture requires getProp",
        ),
        (
            r#"          - setProp: "0xdf00"
            value: 1
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "recordMember capture requires getProp",
        ),
        (
            r#"          - awaitUntil:
              source: { poll: "0xd212" }
              until: { prop: "0xdf00", eq: 4 }
              timeoutMs: 100
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "awaitUntil support only propValue",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: "   ", as: recordMember, member: "0xdf00" }]"#,
            "bind must not be empty",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: mode, as: recordMember }]"#,
            "requires member",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: mode, as: recordMember, member: "0xzzzz" }]"#,
            "invalid member code",
        ),
        (
            r#"          - getProp: "0xdf00"
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "declare a recordStream payload",
        ),
        (
            r#"          - getProp: "0xd999"
            captures: [{ bind: mode, as: recordMember, member: "0xdf00" }]"#,
            "unknown property",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: mode, as: recordMember, member: "0xdf01" }]"#,
            "absent from property",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: label, as: recordMember, member: "0xd22f" }]"#,
            "non-numeric ptpString",
        ),
        (
            r#"          - getProp: "0xdf00"
            captures: [{ bind: mode, as: propValue, member: "0xdf00" }]"#,
            "member is valid only for recordMember",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: raw, as: propValue }]"#,
            "recordStream getProp support only recordMember",
        ),
        (
            r#"          - getProp: "0xd212"
            captures: [{ bind: raw, as: ptpU32Array }]"#,
            "recordStream getProp support only recordMember",
        ),
    ];

    for (step_yaml, expected) in invalid_cases {
        let error = CameraManifest::from_yaml(&wrap(step_yaml))
            .expect_err(&format!("expected failure for:\n{step_yaml}"))
            .to_string();
        assert!(
            error.contains(expected),
            "step:\n{step_yaml}\nexpected {expected:?} in {error:?}"
        );
    }
}
