use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use camera_config::{
    direct_epistemic, no_loss, BundleHeader, CameraContext, CaptureClock, CaptureContext,
    CaptureInterface, CaptureInterfaceType, ClientContext, ClockType, ClockUnit,
    ObservationRecorder, PtpTransport,
};
use camera_initiator::usb::{
    load_usb_session_store, UsbEndpointDescriptor, UsbInterfaceDescriptor, UsbInventoryIo,
    UsbSelection, UsbSessionLifecycle, UsbSessionPlan, UsbSessionTransport, UsbTransferType,
};
use camera_initiator::{
    prepare_session_plan, run_session_plan, SessionPlan, SessionRunOptions, TraceFormat,
    TraceWriter,
};
use camera_protocol_ffi::{ConfigStore, KeyValue};
use ptp_core::{DeviceInfo, OperationResponse, PtpIpPacket, Writer};

fn descriptors() -> Vec<UsbInterfaceDescriptor> {
    vec![UsbInterfaceDescriptor {
        number: 3,
        alternate: 0,
        class: 6,
        subclass: 1,
        protocol: 1,
        endpoints: vec![
            UsbEndpointDescriptor {
                address: 0x81,
                transfer_type: UsbTransferType::Bulk,
                max_packet_size: 1024,
            },
            UsbEndpointDescriptor {
                address: 0x02,
                transfer_type: UsbTransferType::Bulk,
                max_packet_size: 1024,
            },
            UsbEndpointDescriptor {
                address: 0x83,
                transfer_type: UsbTransferType::Interrupt,
                max_packet_size: 64,
            },
        ],
    }]
}

fn session_store() -> Arc<ConfigStore> {
    let index = r#"
manufacturer: TESTCO
families:
  test:
    usb:
      interfaces:
        stillImage: { class: 6, subclass: 1, protocol: 1 }
      establishments:
        usb-claim-open:
          mechanism: usb-claim-open
          activities:
            - id: camera.test.usb-open
              version: 1
              displayRole: openingSession
              defaultExpectedDurationMs: 5
              interactionRequired: false
              executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 6 }
          steps:
            - usbClaim: { interface: stillImage }
            - usbBulkOut: { data: { literal: '10000000010002100000000001000000' } }
            - usbBulkIn: { maxLength: 512, encoding: bytes, captureAs: opened }
            - usbBulkOut: { data: { literal: '0c0000000100011001000000' } }
            - usbBulkIn: { maxLength: 65536, encoding: bytes, captureAs: deviceInfo }
            - usbBulkIn: { maxLength: 512, encoding: bytes, captureAs: deviceInfoResponse }
models:
  - id: tu1
    displayName: Test USB
    inherits: [test]
    manifest: tu1.yaml
"#;
    let body = r#"
schema: camera-config/v1
camera: { manufacturer: TESTCO, model: TU1 }
connections:
  usb:
    kind: usb
    platforms: [linux, macos]
    establishment: usb-claim-open
    commandFraming: usb
    session: { ownership: initiatorOwned }
    events: { delivery: reliable }
    actions:
      keepalive:
        mode: ''
        initiator:
          steps:
            - { setProp: '0xd018', value: 3 }
      getObject:
        mode: ''
        initiator:
          steps:
            - { sendOp: '0x1009', params: [1] }
properties:
  '0xd018':
    name: imageQuality
    type: u16
    access: readWrite
"#;
    ConfigStore::from_manufacturer_index(
        index.into(),
        vec![KeyValue {
            key: "tu1".into(),
            value: body.into(),
        }],
    )
    .unwrap()
}

#[derive(Default)]
struct Script {
    calls: Vec<String>,
    writes: Vec<Vec<u8>>,
    reads: VecDeque<Vec<u8>>,
}

struct ScriptedUsbIo {
    script: Arc<Mutex<Script>>,
    descriptors: Vec<UsbInterfaceDescriptor>,
}

#[async_trait]
impl UsbInventoryIo for ScriptedUsbIo {
    fn descriptors(&self) -> &[UsbInterfaceDescriptor] {
        &self.descriptors
    }

    async fn claim(&mut self, selection: &UsbSelection) -> Result<()> {
        self.script
            .lock()
            .unwrap()
            .calls
            .push(format!("claim:{}", selection.interface));
        Ok(())
    }

    async fn write(&mut self, endpoint: u8, bytes: &[u8]) -> Result<usize> {
        assert_eq!(endpoint, 0x02);
        let mut script = self.script.lock().unwrap();
        let label = match protocol_primitives::usb_ptp::decode(bytes).unwrap() {
            PtpIpPacket::OperationRequest(cmd) => {
                format!("cmd:{:04x}:{}", cmd.code, cmd.transaction_id)
            }
            PtpIpPacket::Data(data) => {
                format!("data:{}:{}", data.transaction_id, data.payload.len())
            }
            other => panic!("unexpected outgoing USB packet: {other:?}"),
        };
        script.calls.push(label);
        script.writes.push(bytes.to_vec());
        Ok(bytes.len())
    }

    async fn read(&mut self, endpoint: u8, max_length: usize) -> Result<Vec<u8>> {
        assert_eq!(endpoint, 0x81);
        let mut script = self.script.lock().unwrap();
        let bytes = script.reads.pop_front().expect("script has a USB read");
        if bytes.len() > max_length {
            script.reads.push_front(bytes[max_length..].to_vec());
            return Ok(bytes[..max_length].to_vec());
        }
        Ok(bytes)
    }

    async fn release(&mut self) -> Result<()> {
        self.script.lock().unwrap().calls.push("release".into());
        Ok(())
    }
}

fn make_trace(dir: &Path) -> (Arc<TraceWriter>, ObservationRecorder) {
    let header = BundleHeader {
        schema: camera_config::OBSERVATION_SCHEMA_VERSION.into(),
        run_id: "usb-session-test".into(),
        record_id: "header".into(),
        ordinal: 0,
        camera: CameraContext {
            manufacturer: "TESTCO".into(),
            model: "TU1".into(),
            body_id: "body".into(),
            firmware: "unknown".into(),
        },
        client: ClientContext {
            artifact: "camera-initiator-test".into(),
            version: "1".into(),
            platform: "test".into(),
        },
        capture: CaptureContext {
            interfaces: vec![CaptureInterface {
                id: "usb".into(),
                interface_type: CaptureInterfaceType::Usb,
                role: "initiator".into(),
            }],
            clocks: vec![CaptureClock {
                id: "process-monotonic".into(),
                clock_type: ClockType::Monotonic,
                unit: ClockUnit::Milliseconds,
            }],
            clock_mappings: vec![],
            loss: no_loss(),
            redactions: vec![],
            tool_versions: BTreeMap::from([("camera-initiator-test".into(), "1".into())]),
            artifacts: vec![],
        },
        epistemic: direct_epistemic(),
    };
    let recorder = ObservationRecorder::open(Some(dir.join("observation.jsonl")), header).unwrap();
    (
        Arc::new(
            TraceWriter::with_observations(
                TraceFormat::Jsonl,
                Box::new(Vec::<u8>::new()),
                recorder.clone(),
                "usb".into(),
                "session".into(),
            )
            .with_ptp_transport(PtpTransport::Usb),
        ),
        recorder,
    )
}

fn response(code: u16, tid: u32) -> Vec<u8> {
    protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationResponse(OperationResponse {
        code,
        transaction_id: tid,
        params: vec![],
    }))
    .unwrap()
}

fn device_info_bytes() -> Vec<u8> {
    let info = DeviceInfo {
        standard_version: 100,
        vendor_extension_id: 6,
        vendor_extension_version: 1,
        vendor_extension_desc: "test".into(),
        functional_mode: 0,
        operations_supported: vec![0x1001, 0x1002, 0x1003, 0x1009, 0x1016],
        events_supported: vec![],
        device_properties_supported: vec![0xd018],
        capture_formats: vec![],
        image_formats: vec![0x3812],
        manufacturer: "TESTCO".into(),
        model: "TU1".into(),
        device_version: "1.0".into(),
        serial_number: "0001".into(),
    };
    let mut writer = Writer::new();
    info.encode(&mut writer).unwrap();
    writer.into_vec()
}

#[test]
fn usb_session_plan_and_custom_manifest_store_loading() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/camera-config-data/fuji");
    let temp = tempfile::tempdir().unwrap();
    let custom_manifest = temp.path().join("custom-probe.yaml");
    std::fs::write(
        &custom_manifest,
        std::fs::read_to_string(root.join("gfx100ii/gfx100ii.yaml")).unwrap(),
    )
    .unwrap();

    // Custom manifest outside the index tree loads against the family index contract.
    let store = load_usb_session_store(
        &custom_manifest,
        &root.join("index.yaml"),
        "gfx100ii",
        Some(&root.join("fuji.yaml")),
        &[],
    )
    .unwrap();
    let plan = UsbSessionPlan::prepare(&store, "gfx100ii", "usb", 1024 * 1024).unwrap();
    assert_eq!(plan.interface_triple(), (6, 1, 1));

    // Daemon-owned passthrough and zero max_bytes are rejected before touching hardware.
    assert!(UsbSessionPlan::prepare(&store, "gfx100ii", "usb-passthrough", 1024 * 1024).is_err());
    assert!(UsbSessionPlan::prepare(&store, "gfx100ii", "usb", 0).is_err());
    assert!(load_usb_session_store(
        &custom_manifest,
        &root.join("index.yaml"),
        "no-such-model",
        Some(&root.join("fuji.yaml")),
        &[],
    )
    .is_err());
}

#[tokio::test]
async fn usb_session_runs_data_out_streaming_zlp_and_clean_close() {
    let temp = tempfile::tempdir().unwrap();
    let (trace, _recorder) = make_trace(temp.path());
    let store = session_store();
    let usb_plan = UsbSessionPlan::prepare(&store, "tu1", "usb", 1024 * 1024).unwrap();

    // Coalesce establishment GetDeviceInfo Data + Response in one bulk IN read.
    let mut devinfo_coalesced =
        protocol_primitives::usb_ptp::encode_data(0x1001, 1, &device_info_bytes());
    devinfo_coalesced.extend(response(0x2001, 1));

    // Multi-chunk GetObject response with an empty ZLP between chunks.
    let object_payload = vec![0xABu8; 4096];
    let object_data = protocol_primitives::usb_ptp::encode_data(0x1009, 3, &object_payload);

    let script = Arc::new(Mutex::new(Script {
        reads: VecDeque::from([
            response(0x2001, 0),          // OpenSession OK
            devinfo_coalesced,            // Coalesced GetDeviceInfo Data + OK
            response(0x2001, 2),          // SetDevicePropValue(0xd018) OK
            vec![],                       // ZLP skipped cleanly
            object_data[..1024].to_vec(), // Chunk 1
            vec![],                       // ZLP skipped cleanly
            object_data[1024..].to_vec(), // Chunk 2
            response(0x2001, 3),          // GetObject OK
            response(0x2001, 4),          // CloseSession OK
        ]),
        ..Script::default()
    }));

    let transport = UsbSessionTransport::new(
        Box::new(ScriptedUsbIo {
            script: Arc::clone(&script),
            descriptors: descriptors(),
        }),
        &usb_plan,
        Duration::from_secs(2),
        1024 * 1024,
        Arc::clone(&trace),
    )
    .unwrap();
    let lifecycle = UsbSessionLifecycle::new(
        Arc::clone(&store),
        usb_plan,
        Arc::clone(&transport),
        Arc::clone(&trace),
    );

    let session_plan = SessionPlan::from_yaml(
        r#"
schema: camera-initiator-session/v1
steps:
  - { id: set-quality, kind: action, action: keepalive }
  - { id: pull-object, kind: action, action: getObject }
"#,
    )
    .unwrap();
    let prepared = prepare_session_plan(session_plan, &store, "usb").unwrap();

    let report = run_session_plan(
        &prepared,
        Arc::clone(&store),
        lifecycle,
        Arc::clone(&trace),
        SessionRunOptions {
            output_dir: temp.path().join("out"),
            run_id: "usb-session-test".into(),
            connection: "usb".into(),
            trace_path: "-".into(),
            observation_path: temp.path().join("observation.jsonl"),
            runtime_params: vec![],
            handoff_timeout: Duration::from_secs(2),
        },
    )
    .await
    .unwrap();
    transport.cleanup().await.unwrap();

    assert_eq!(report.steps.len(), 2);
    let calls = script.lock().unwrap().calls.clone();
    assert_eq!(
        calls,
        vec![
            "claim:3",
            "cmd:1002:0",
            "cmd:1001:1",
            "cmd:1016:2",
            "data:2:2",
            "cmd:1009:3",
            "cmd:1003:4",
            "release",
        ]
    );

    let retained = std::fs::read_to_string(temp.path().join("observation.jsonl")).unwrap();
    camera_config::validate_bundles(&[&retained]).unwrap();
    assert!(retained.contains("\"interfaceType\":\"usb\""));
}

#[tokio::test]
async fn usb_session_streaming_receive_bytes_and_invalidation() {
    use camera_protocol_ffi::{PtpExecutorTransport, PtpStreamingTransport, UsbExecutorTransport};

    let temp = tempfile::tempdir().unwrap();
    let (trace, _recorder) = make_trace(temp.path());
    let store = session_store();
    let usb_plan = UsbSessionPlan::prepare(&store, "tu1", "usb", 1024 * 1024).unwrap();

    let script = Arc::new(Mutex::new(Script {
        reads: VecDeque::from([response(0x2001, 0), vec![], b"hello-world".to_vec()]),
        ..Script::default()
    }));

    let transport = UsbSessionTransport::new(
        Box::new(ScriptedUsbIo {
            script: Arc::clone(&script),
            descriptors: descriptors(),
        }),
        &usb_plan,
        Duration::from_secs(2),
        1024 * 1024,
        Arc::clone(&trace),
    )
    .unwrap();

    transport.claim_interface(6, 1, 1).await.unwrap();
    transport
        .bulk_out(
            protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationRequest(
                ptp_core::OperationRequest {
                    data_phase_info: 1,
                    code: 0x1002,
                    transaction_id: 0,
                    params: vec![1],
                },
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let _ = transport.bulk_in(512).await.unwrap();

    // Streaming read skips ZLP and returns raw bytes.
    let bytes = transport.receive_command_bytes(64).await.unwrap();
    assert_eq!(bytes, b"hello-world");

    // Lock-free poisoning immediately rejects subsequent operations and skips CloseSession.
    transport.invalidate_command_session("injected fault".into());
    assert!(transport.receive_command_bytes(64).await.is_err());
    assert!(transport.next_command_frame().await.is_err());
    assert!(
        PtpExecutorTransport::send_command_frame(&*transport, vec![0; 12])
            .await
            .is_err()
    );
    assert!(transport.bulk_out(vec![0; 12]).await.is_err());
    transport.cleanup().await.unwrap();

    let calls = script.lock().unwrap().calls.clone();
    assert!(!calls.iter().any(|c| c.starts_with("cmd:1003:")));
    assert_eq!(calls.last().unwrap(), "release");
}

#[tokio::test]
async fn usb_session_reuses_already_open_session_and_closes_on_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let (trace, _recorder) = make_trace(temp.path());
    let store = session_store();
    let usb_plan = UsbSessionPlan::prepare(&store, "tu1", "usb", 1024 * 1024).unwrap();

    let script = Arc::new(Mutex::new(Script {
        reads: VecDeque::from([
            response(0x201e, 0), // SessionAlreadyOpen reused
            protocol_primitives::usb_ptp::encode_data(0x1001, 1, &device_info_bytes()),
            response(0x2001, 1), // GetDeviceInfo OK
            response(0x2001, 2), // SetDevicePropValue OK
            response(0x2001, 3), // CloseSession OK
        ]),
        ..Script::default()
    }));

    let transport = UsbSessionTransport::new(
        Box::new(ScriptedUsbIo {
            script: Arc::clone(&script),
            descriptors: descriptors(),
        }),
        &usb_plan,
        Duration::from_secs(2),
        1024 * 1024,
        Arc::clone(&trace),
    )
    .unwrap();
    let lifecycle = UsbSessionLifecycle::new(
        Arc::clone(&store),
        usb_plan,
        Arc::clone(&transport),
        Arc::clone(&trace),
    );

    let session_plan = SessionPlan::from_yaml(
        r#"
schema: camera-initiator-session/v1
steps:
  - { id: set-quality, kind: action, action: keepalive }
"#,
    )
    .unwrap();
    let prepared = prepare_session_plan(session_plan, &store, "usb").unwrap();

    run_session_plan(
        &prepared,
        Arc::clone(&store),
        lifecycle,
        Arc::clone(&trace),
        SessionRunOptions {
            output_dir: temp.path().join("out"),
            run_id: "usb-reuse-test".into(),
            connection: "usb".into(),
            trace_path: "-".into(),
            observation_path: temp.path().join("observation.jsonl"),
            runtime_params: vec![],
            handoff_timeout: Duration::from_secs(2),
        },
    )
    .await
    .unwrap();
    transport.cleanup().await.unwrap();

    let calls = script.lock().unwrap().calls.clone();
    assert_eq!(calls.first().unwrap(), "claim:3");
    assert!(calls.contains(&"cmd:1016:2".into()));
    assert!(calls.contains(&"cmd:1003:3".into()));
    assert_eq!(calls.last().unwrap(), "release");
}
