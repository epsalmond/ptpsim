use camera_config::CameraManifest;

const YAML: &str = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Body, firmware: "1.0" }
properties:
  "0xd02a":
    name: stillIso
    type: u32
    access: readWrite
    valueRows:
      - { label: "6400", raw: 6400 }
      - { label: "12800", raw: 12800 }
      - { label: "25600", raw: 1073767424 }
    valueEncoding:
      sentinel:
        mask: 2147483648
        meaning: autoCeiling
        labelPrefix: AUTO
      masks:
        - { mask: 1073741824, meaning: extendedSensitivity, labelPrefix: EXT }
        - { mask: 3221225472, meaning: combinedSensitivity, labelPrefix: COMBO }
        - { mask: 2147483648, meaning: alternateAutoCeiling, labelPrefix: ALT_AUTO }
"#;

#[test]
fn property_value_rows_and_sentinel_codec_are_manifest_driven() {
    let m = CameraManifest::from_yaml(YAML).expect("manifest loads");
    let p = m.property(0xd02a).expect("property exists");
    assert_eq!(p.value_rows.len(), 3);
    assert_eq!(
        p.value_encoding
            .as_ref()
            .and_then(|enc| enc.sentinel.as_ref())
            .expect("sentinel")
            .meaning
            .as_deref(),
        Some("autoCeiling")
    );

    assert_eq!(m.value_label(0xd02a, 6400), Some("6400"));
    assert_eq!(
        m.decode_property_label(0xd02a, 0x8000_1900).as_deref(),
        Some("AUTO 6400")
    );
    assert_eq!(m.encode_property_raw(0xd02a, "6400"), Some(6400));
    assert_eq!(
        m.encode_property_raw(0xd02a, "AUTO 6400"),
        Some(0x8000_1900)
    );
    assert_eq!(m.value_label(0xd02a, 0x4000_6400), Some("25600"));
    assert_eq!(
        m.decode_property_label(0xd02a, 0x4000_1900).as_deref(),
        Some("EXT 6400")
    );
    assert_eq!(m.encode_property_raw(0xd02a, "EXT 6400"), Some(0x4000_1900));
    assert_eq!(
        m.decode_property_label(0xd02a, 0xc000_1900).as_deref(),
        Some("COMBO 6400")
    );
    assert_eq!(
        m.encode_property_raw(0xd02a, "COMBO 6400"),
        Some(0xc000_1900)
    );
    assert_eq!(
        m.encode_property_raw(0xd02a, "ALT_AUTO 6400"),
        Some(0x8000_1900)
    );
    assert_eq!(m.encode_property_raw(0xd02a, "AUTO 25600"), None);
}

#[test]
fn scoped_value_profiles_resolve_by_connection_and_mode() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Body, firmware: "1.0" }
properties:
  "0xd02a":
    name: stillIso
    type: u32
    access: readWrite
    valueProfiles:
      - connection: app
        mode: shooting/stills
        rows:
          - { label: "80", raw: 80 }
          - { label: "50", raw: 50, legal: false, writeStoreRaw: 80 }
          - { label: "25600", raw: 1073767424, aliases: [25600] }
        evidence: [valueCapability]
"#;
    let m = CameraManifest::from_yaml(yaml).expect("manifest loads");
    let profile = m
        .value_profile_for(0xd02a, "app", "shooting/stills/manual")
        .expect("profile covers child stills mode");
    assert_eq!(profile.rows.len(), 3);
    assert!(profile.rows.iter().any(|row| row.raw == 80 && row.legal));
    assert!(profile
        .rows
        .iter()
        .any(|row| row.raw == 50 && !row.legal && row.write_store_raw == Some(80)));
    let extended = m
        .property(0xd02a)
        .unwrap()
        .profile_row_for_write(profile, 25600)
        .expect("alias resolves to flagged canonical row");
    assert_eq!(extended.raw, 0x4000_6400);
}

#[test]
fn fnumber_decoder_formats_scaled_apertures_and_rejects_invalid_inputs() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Body, firmware: "1.0" }
properties:
  "0x5007":
    name: aperture
    type: u16
    access: readWrite
    valueRows:
      - { label: "F2.8", raw: 280 }
    valueEncoding:
      decoder: { kind: fNumber, scale: 100 }
  "0x5008":
    name: invalidScaleAperture
    type: u16
    access: readOnly
    valueEncoding:
      decoder: { kind: fNumber, scale: 50 }
"#;
    let m = CameraManifest::from_yaml(yaml).expect("manifest loads");
    for (raw, expected) in [
        (95, "F0.95"),
        (100, "F1.0"),
        (125, "F1.25"),
        (170, "F1.7"),
        (200, "F2.0"),
        (280, "F2.8"),
        (360, "F3.6"),
        (900, "F9.0"),
        (1000, "F10"),
        (1050, "F10.5"),
        (1100, "F11"),
        (3200, "F32"),
    ] {
        assert_eq!(
            m.decode_property_label(0x5007, raw).as_deref(),
            Some(expected),
            "raw {raw}"
        );
    }
    assert_eq!(m.decode_property_label(0x5007, 0), None);
    assert_eq!(m.decode_property_label(0x5007, -100), None);
    assert_eq!(m.decode_property_label(0x5008, 280), None);
}

#[test]
fn fnumber_encoder_inverts_scaled_labels_and_rejects_invalid_inputs() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Body, firmware: "1.0" }
properties:
  "0x5007":
    name: aperture
    type: u16
    access: readWrite
    valueRows:
      - { label: "F2.8", raw: 285 }
    labels:
      "315": "F3.1"
    valueEncoding:
      decoder: { kind: fNumber, scale: 100 }
  "0x5008":
    name: invalidScaleAperture
    type: u16
    access: readOnly
    valueEncoding:
      decoder: { kind: fNumber, scale: 50 }
  "0x5009":
    name: unitScaleAperture
    type: u16
    access: readWrite
    valueEncoding:
      decoder: { kind: fNumber, scale: 1 }
  "0x500a":
    name: tenthScaleAperture
    type: u16
    access: readWrite
    valueEncoding:
      decoder: { kind: fNumber, scale: 10 }
  "0x500b":
    name: thousandthScaleAperture
    type: u32
    access: readWrite
    valueEncoding:
      decoder: { kind: fNumber, scale: 1000 }
  "0x500c":
    name: zeroScaleAperture
    type: u16
    access: readOnly
    valueEncoding:
      decoder: { kind: fNumber, scale: 0 }
  "0x500d":
    name: negativeScaleAperture
    type: u16
    access: readOnly
    valueEncoding:
      decoder: { kind: fNumber, scale: -100 }
  "0x500e":
    name: sentinelAperture
    type: u32
    access: readWrite
    valueEncoding:
      sentinel: { mask: 2147483648, meaning: autoCeiling, labelPrefix: AUTO }
      decoder: { kind: fNumber, scale: 100 }
"#;
    let m = CameraManifest::from_yaml(yaml).expect("manifest loads");

    // Static valueRows and labels take precedence over algorithmic parsing.
    assert_eq!(m.encode_property_raw(0x5007, "F2.8"), Some(285));
    assert_eq!(m.encode_property_raw(0x5007, "F3.1"), Some(315));

    // Round-trip decoded labels across scale: 100.
    for (raw, label) in [
        (5, "F0.05"),
        (95, "F0.95"),
        (100, "F1.0"),
        (125, "F1.25"),
        (170, "F1.7"),
        (200, "F2.0"),
        (360, "F3.6"),
        (900, "F9.0"),
        (1000, "F10"),
        (1050, "F10.5"),
        (1100, "F11"),
        (3200, "F32"),
        (4500, "F45"),
        (i64::MAX, "F92233720368547758.07"),
    ] {
        assert_eq!(
            m.decode_property_label(0x5007, raw).as_deref(),
            Some(label),
            "decode raw {raw}"
        );
        assert_eq!(
            m.encode_property_raw(0x5007, label),
            Some(raw),
            "encode label {label}"
        );
    }

    // Equivalent exact-precision forms without canonical trimming still encode.
    assert_eq!(m.encode_property_raw(0x5007, "F2"), Some(200));
    assert_eq!(m.encode_property_raw(0x5007, "F10.0"), Some(1000));
    assert_eq!(m.encode_property_raw(0x5007, "F3.60"), Some(360));

    // Other valid power-of-ten scales round-trip and enforce precision limits.
    for (raw, label) in [(2, "F2.0"), (10, "F10")] {
        assert_eq!(m.decode_property_label(0x5009, raw).as_deref(), Some(label));
        assert_eq!(m.encode_property_raw(0x5009, label), Some(raw));
    }
    assert_eq!(m.encode_property_raw(0x5009, "F2"), Some(2));
    assert_eq!(m.encode_property_raw(0x5009, "F2.5"), None);
    assert_eq!(m.encode_property_raw(0x5009, "F2.00"), None);

    assert_eq!(m.encode_property_raw(0x500a, "F3.6"), Some(36));
    assert_eq!(m.encode_property_raw(0x500a, "F3.65"), None);

    assert_eq!(m.encode_property_raw(0x500b, "F3.655"), Some(3655));
    assert_eq!(m.encode_property_raw(0x500b, "F3.6555"), None);

    // Reject invalid, non-positive, overflowing, or over-precision labels.
    for invalid in [
        "",
        "F",
        "F.",
        "F0",
        "F0.0",
        "F0.00",
        "F-2.8",
        "F+2.8",
        "F-0.95",
        "F3.655",
        "F3.600",
        "F0.005",
        "F.95",
        "F2.",
        "F2.8.1",
        "F02.8",
        "F00.95",
        "f3.6",
        "f/3.6",
        "3.6",
        " F3.6",
        "F3.6 ",
        "F 3.6",
        "AUTO",
        "F92233720368547758.08",
        "F99999999999999999999",
    ] {
        assert_eq!(
            m.encode_property_raw(0x5007, invalid),
            None,
            "invalid label {invalid:?} must be rejected"
        );
    }

    // Non-power-of-ten or non-positive scales reject encoding.
    assert_eq!(m.encode_property_raw(0x5008, "F2.8"), None);
    assert_eq!(m.encode_property_raw(0x500c, "F2.8"), None);
    assert_eq!(m.encode_property_raw(0x500d, "F2.8"), None);

    // Sentinel masks compose symmetrically with FNumber decoding and encoding.
    assert_eq!(
        m.decode_property_label(0x500e, 0x8000_0000 | 360)
            .as_deref(),
        Some("AUTO F3.6")
    );
    assert_eq!(
        m.encode_property_raw(0x500e, "AUTO F3.6"),
        Some(0x8000_0000 | 360)
    );
    assert_eq!(
        m.encode_property_raw(0x500e, "AUTO F21474836.48"),
        None,
        "base value colliding with sentinel mask must be rejected"
    );
}
