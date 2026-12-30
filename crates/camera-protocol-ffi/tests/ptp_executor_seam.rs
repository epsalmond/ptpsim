//! #250 acceptance: real manifest EntrySteps cross the foreign async seam as
//! encoded PTP frames while Rust owns ordering, tolerance and deadlines.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use camera_config::CameraManifest;
use camera_media_store::{MediaStore, ObjectQuery};
use camera_protocol_ffi::{
    close_ptp_ip_session, open_ptp_ip_session, parse_action_verb,
    run_initiator_action as execute_initiator_action,
    run_initiator_action_to_sink as execute_initiator_action_to_sink, run_mode_entry,
    run_mode_entry_txn, run_mode_reestablishment_exit, run_selected_object_preparation,
    ActionArgument, ActionInvocationRequest, ActionRole, ActionValue, ActionVerb, ConfigStore,
    ConnectionActivityEvent, ConnectionActivityFailure, ConnectionActivityObserver,
    ConnectionActivityRetry, ConnectionActivityTerminalSummary, ExecutorStepFailureKind,
    PtpDataOutput, PtpDataOutputSink, PtpDataOutputSinkError, PtpExecutionOutcome,
    PtpExecutorError, PtpExecutorTransport, PtpFraming, PtpIpSessionError, PtpRuntimeValue,
    PtpSessionOpenResult, PtpTransactionError, PtpTransactionEvent, PtpTransactionResult,
    PtpTransactionTransport, PtpTransportError, SocketRole, StepObserver, StepOutcome, StepReport,
};
use camera_sim::{Engine, FaultMutation, FaultSelector, FaultSpec, FaultStage, Reply};
use futures::executor::block_on;
use ptp_core::{OperationRequest, PtpCodec, PtpIpPacket};

mod common;

fn unique_temp_root(prefix: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "{prefix}-{nanos}-{count}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ))
}

fn fault(
    operation: u16,
    params: Option<Vec<u32>>,
    count: Option<u32>,
    mutation: FaultMutation,
) -> FaultSpec {
    FaultSpec {
        selector: FaultSelector {
            operation,
            params,
            skip: 0,
            count,
        },
        mutation,
    }
}

fn data(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/camera-config-data")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn store() -> Arc<ConfigStore> {
    store_from_body(data("fuji/gfx100ii/gfx100ii.yaml"))
}

fn store_with_standard_app_framing() -> Arc<ConfigStore> {
    let body = data("fuji/gfx100ii/gfx100ii.yaml").replacen(
        "commandFraming: compressed",
        "commandFraming: standard",
        1,
    );
    store_from_body(body)
}
fn store_with_app_probe(command_framing: &str) -> Arc<ConfigStore> {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let body = if command_framing == "compressed" {
        original.clone()
    } else {
        original.replacen(
            "commandFraming: compressed",
            &format!("commandFraming: {command_framing}"),
            1,
        )
    };
    let anchor =
        "      - to: shooting/stills          # enter live-view from a cold App connection\n        steps:\n";
    let body = body.replacen(
        anchor,
        &format!("{anchor}          - {{ getProp: \"0xd212\" }}\n"),
        1,
    );
    assert_ne!(body, original, "cold-entry probe anchor missing");
    store_from_body(body)
}

fn body_with_cold_entry_activities() -> String {
    data("fuji/gfx100ii/gfx100ii.yaml").replacen(
        "      - to: shooting/stills          # enter live-view from a cold App connection\n        steps:",
        r#"      - to: shooting/stills          # enter live-view from a cold App connection
        activities:
          - id: camera.test.bootstrap
            version: 1
            displayRole: preparingConnection
            defaultExpectedDurationMs: 10
            interactionRequired: false
            executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 5 }
          - id: camera.test.stream
            version: 1
            displayRole: openingSession
            defaultExpectedDurationMs: 10
            interactionRequired: false
            executorSpan: { sequence: steps, startStep: 5, endStepExclusive: 7 }
        steps:"#,
        1,
    )
}

fn store_with_cold_entry_activities() -> Arc<ConfigStore> {
    store_from_body(body_with_cold_entry_activities())
}

fn store_with_cold_entry_activity_retry() -> Arc<ConfigStore> {
    let body = body_with_cold_entry_activities().replacen(
        r#"          - { setProp: "0xdf01", value: 0x16 }   # functionMode = 22 (live-view)"#,
        r#"          - retry:
              whenResponseCodes: ["0x2019"]
              maxAttempts: 2
              retryDelayMs: 0
              steps:
                - { setProp: "0xdf01", value: 0x16 }"#,
        1,
    );
    store_from_body(body)
}

fn store_with_tolerant_reopen() -> Arc<ConfigStore> {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    // Anchor on the transfer→stills edge's unique comment so the injection
    // cannot silently no-op or land in the cold entry if alignment changes.
    let anchor =
        "# switches FunctionMode in-session (device-validated 2026-07-31).\n        steps:\n";
    let body = original.replacen(
        anchor,
        &format!("{anchor}          - {{ reopenSession: {{}}, tolerant: true }}\n"),
        1,
    );
    assert_ne!(
        body, original,
        "tolerant-reopen anchor missing from gfx100ii.yaml"
    );
    store_from_body(body)
}

fn store_with_tolerant_prime_retry() -> Arc<ConfigStore> {
    let body = data("fuji/gfx100ii/gfx100ii.yaml").replacen(
        r#"            - { sendOp: "0x9022" }"#,
        r#"            - tolerant: true
              retry:
                whenResponseCodes: ["0x2019"]
                maxAttempts: 3
                retryDelayMs: 0
                steps:
                  - { sendOp: "0x9022" }"#,
        1,
    );
    store_from_body(body)
}

fn store_without_decode_retry() -> Arc<ConfigStore> {
    let body = data("fuji/gfx100ii/gfx100ii.yaml")
        .replace("                whenFailureClasses: [\"decode\"]\n", "");
    store_from_body(body)
}

fn store_with_uncaptured_scalar_event_predicate() -> Arc<ConfigStore> {
    let body = data("fuji/gfx100ii/gfx100ii.yaml")
        .replacen(
            r#"            - { sendOp: "0x100e", params: [0, 0] }"#,
            r#"            - { getProp: "0xdf01" }
            - { sendOp: "0x100e", params: [0, 0] }"#,
            1,
        )
        .replacen(
            "                until: { all: [] }",
            r#"                until: { prop: "0xdf01", eq: 0x16 }"#,
            1,
        );
    store_from_body(body)
}

fn store_with_composite_poll_action() -> Arc<ConfigStore> {
    let body = data("fuji/gfx100ii/gfx100ii.yaml").replacen(
        r#"            - { sendOp: "0x100e", params: [0, 0] }"#,
        r#"            - awaitUntil:
                source: { poll: "0xd212" }
                until: { prop: "0xd209", eq: 0 }
                timeoutMs: 1000
            - { sendOp: "0x100e", params: [0, 0] }"#,
        1,
    );
    store_from_body(body)
}

fn store_from_body(body: String) -> Arc<ConfigStore> {
    ConfigStore::from_manufacturer_index_with_defaults(
        common::data("fuji/index.yaml"),
        common::data("fuji/fuji.yaml"),
        common::real_fuji_bodies_with("gfx100ii", body),
    )
    .expect("GFX store loads")
}

fn typed_action_store(steps: &str) -> Arc<ConfigStore> {
    ConfigStore::from_bundle(
        format!(
            r#"schema: camera-config/v1
camera: {{ manufacturer: Test, model: Typed, firmware: "1" }}
properties:
  "0xd209": {{ name: autofocusResult, type: u16, access: readWrite }}
  "0xd395":
    name: focusArea
    type: str
    access: readWrite
    structuredText:
      delimiter: ","
      fields:
        - {{ name: x, scalar: signedInteger }}
        - {{ name: y, scalar: signedInteger }}
        - {{ name: size, scalar: signedInteger }}
connections:
  app:
    commandFraming: compressed
    actions:
      autofocusLock:
        mode: ""
        initiator:
          params:
            - {{ name: focusArea, kind: string, required: false }}
          steps:
{steps}
"#
        ),
        None,
    )
    .expect("typed action store")
}

fn typed_action_request(
    store: &ConfigStore,
    parameters: Vec<ActionArgument>,
) -> ActionInvocationRequest {
    ActionInvocationRequest {
        catalog_revision: store.action_catalog().revision,
        action_id: "autofocusLock".into(),
        connection: "app".into(),
        mode: String::new(),
        role: ActionRole::Initiator,
        parameters,
    }
}

fn pcss_autofocus_request(
    store: &ConfigStore,
    action_id: &str,
    parameters: Vec<ActionArgument>,
) -> ActionInvocationRequest {
    ActionInvocationRequest {
        catalog_revision: store.action_catalog().revision,
        action_id: action_id.into(),
        connection: "wireless-tether".into(),
        mode: "shooting/stills".into(),
        role: ActionRole::Initiator,
        parameters,
    }
}

fn action_request(
    store: &ConfigStore,
    connection: &str,
    action: ActionVerb,
    runtime_params: Vec<PtpRuntimeValue>,
) -> ActionInvocationRequest {
    let catalog = store.action_catalog();
    let action_id = catalog
        .actions
        .iter()
        .find(|entry| {
            entry.connection == connection
                && parse_action_verb(entry.action_id.clone()) == Some(action)
        })
        .expect("cataloged action")
        .action_id
        .clone();
    let mode = store
        .action(connection.into(), action)
        .expect("manifest action")
        .mode;
    ActionInvocationRequest {
        catalog_revision: catalog.revision,
        action_id,
        connection: connection.into(),
        mode,
        role: ActionRole::Initiator,
        parameters: runtime_params
            .into_iter()
            .map(|value| ActionArgument {
                name: value.key,
                value: ActionValue::U64 { value: value.value },
            })
            .collect(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_initiator_action(
    store: Arc<ConfigStore>,
    connection: String,
    action: ActionVerb,
    transport: Arc<dyn PtpExecutorTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    runtime_params: Vec<PtpRuntimeValue>,
) -> Result<PtpExecutionOutcome, PtpExecutorError> {
    let request = action_request(&store, &connection, action, runtime_params);
    execute_initiator_action(store, request, transport, observer, activity_observer).await
}

#[allow(clippy::too_many_arguments)]
async fn run_initiator_action_to_sink(
    store: Arc<ConfigStore>,
    connection: String,
    action: ActionVerb,
    transport: Arc<dyn PtpExecutorTransport>,
    observer: Arc<dyn StepObserver>,
    activity_observer: Arc<dyn ConnectionActivityObserver>,
    sink: Arc<dyn PtpDataOutputSink>,
    runtime_params: Vec<PtpRuntimeValue>,
) -> Result<PtpExecutionOutcome, PtpExecutorError> {
    let request = action_request(&store, &connection, action, runtime_params);
    execute_initiator_action_to_sink(store, request, transport, observer, activity_observer, sink)
        .await
}

#[derive(Default)]
struct TripwireExecutorTransport(AtomicUsize);

impl TripwireExecutorTransport {
    fn touched(&self) -> PtpTransportError {
        self.0.fetch_add(1, Ordering::SeqCst);
        PtpTransportError::Failed {
            detail: "preflight reached transport".into(),
        }
    }

    fn touches(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for TripwireExecutorTransport {
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        Err(self.touched())
    }

    async fn send_command_frame(&self, _frame: Vec<u8>) -> Result<(), PtpTransportError> {
        Err(self.touched())
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        Err(self.touched())
    }

    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        Err(self.touched())
    }

    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Err(self.touched())
    }

    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        Err(self.touched())
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        Err(self.touched())
    }

    async fn sleep(&self, _ms: u32) -> Result<(), PtpTransportError> {
        Err(self.touched())
    }
}

#[test]
fn optional_runtime_set_prop_skip_succeeds_without_io_metadata() {
    let store = typed_action_store(
        r#"            - setProp: "0xd395"
              value: { runtime: focusArea, ifMissing: skip }"#,
    );
    let transport = Arc::new(TripwireExecutorTransport::default());
    let reports = Arc::new(Reports::default());
    let outcome = block_on(execute_initiator_action(
        store.clone(),
        typed_action_request(&store, Vec::new()),
        transport.clone(),
        reports.clone(),
        Arc::new(Activities::default()),
    ))
    .expect("omitted optional setProp skips");

    assert_eq!(transport.touches(), 0);
    assert_eq!(outcome.steps_run, 1);
    let reports = reports.0.lock().expect("reports");
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .all(|report| report.operation.is_none() && report.property.is_none()));
}

#[test]
fn runtime_set_prop_type_and_structure_fail_before_io() {
    let store = typed_action_store(
        r#"            - setProp: "0xd395"
              value: { runtime: focusArea, ifMissing: skip }"#,
    );
    let transport = Arc::new(TripwireExecutorTransport::default());
    let wrong_type = block_on(execute_initiator_action(
        store.clone(),
        typed_action_request(
            &store,
            vec![ActionArgument {
                name: "focusArea".into(),
                value: ActionValue::U64 { value: 1 },
            }],
        ),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect_err("wrong type must fail");
    assert!(matches!(
        wrong_type,
        PtpExecutorError::ActionRejected { ref code, .. } if code == "wrongParameterType"
    ));
    assert_eq!(transport.touches(), 0);

    let malformed = block_on(execute_initiator_action(
        store.clone(),
        typed_action_request(
            &store,
            vec![ActionArgument {
                name: "focusArea".into(),
                value: ActionValue::String {
                    value: "1,not-a-number,3".into(),
                },
            }],
        ),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect_err("malformed structured text must fail");
    assert!(matches!(malformed, PtpExecutorError::StepFailed { .. }));
    assert_eq!(transport.touches(), 0);
}

#[test]
fn runtime_string_set_prop_uses_exact_ptp_str_payload() {
    let store = typed_action_store(
        r#"            - setProp: "0xd395"
              value: { runtime: focusArea, ifMissing: skip }"#,
    );
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(execute_initiator_action(
        store.clone(),
        typed_action_request(
            &store,
            vec![ActionArgument {
                name: "focusArea".into(),
                value: ActionValue::String {
                    value: "1,2,-3".into(),
                },
            }],
        ),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect("valid structured string write");

    assert_eq!(
        transport.data_writes(0x1016, &[0xd395]),
        [vec![
            7, b'1', 0, b',', 0, b'2', 0, b',', 0, b'-', 0, b'3', 0, 0, 0,
        ]]
    );
}

#[test]
fn await_until_capture_reuses_terminal_poll_value() {
    let store = typed_action_store(
        r#"            - awaitUntil:
                source: { poll: "0xd209" }
                until: { prop: "0xd209", eq: 0 }
                timeoutMs: 1000
              captures: [{ bind: autofocusResult, as: propValue }]"#,
    );
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let outcome = block_on(execute_initiator_action(
        store.clone(),
        typed_action_request(&store, Vec::new()),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect("await captures terminal property");

    assert_eq!(transport.request_count(0x1015, &[0xd209]), 1);
    assert!(outcome.scope.iter().any(|value| {
        value.key == "autofocusResult" && matches!(value.value, ActionValue::U64 { value: 0 })
    }));
}

#[test]
fn bundled_pcss_autofocus_omits_or_encodes_focus_area_and_captures_terminal_poll() {
    let store = store();

    let omitted_transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    omitted_transport.invoke_pcss_autofocus_responder(None);
    let omitted = block_on(execute_initiator_action(
        store.clone(),
        pcss_autofocus_request(&store, "autofocusLock", Vec::new()),
        omitted_transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect("omitted focusArea skips D395");
    assert_eq!(omitted_transport.request_count(0x1016, &[0xd395]), 0);
    assert_eq!(omitted_transport.request_count(0x1015, &[0xd209]), 2);
    assert!(omitted.scope.iter().any(|value| {
        value.key == "autofocusResult" && matches!(value.value, ActionValue::U64 { value: 3 })
    }));

    let present_transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    present_transport.invoke_pcss_autofocus_responder(Some(2));
    let present = block_on(execute_initiator_action(
        store.clone(),
        pcss_autofocus_request(
            &store,
            "autofocusLock",
            vec![ActionArgument {
                name: "focusArea".into(),
                value: ActionValue::String {
                    value: "-12,34,5".into(),
                },
            }],
        ),
        present_transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
    ))
    .expect("valid focusArea executes");
    assert_eq!(
        present_transport.data_writes(0x1016, &[0xd395]),
        [vec![
            9, b'-', 0, b'1', 0, b'2', 0, b',', 0, b'3', 0, b'4', 0, b',', 0, b'5', 0, 0, 0,
        ]]
    );
    assert_eq!(
        present_transport.request_count(0x1015, &[0xd209]),
        2,
        "the satisfying poll value is captured without an extra D209 read"
    );
    assert!(present.scope.iter().any(|value| {
        value.key == "autofocusResult" && matches!(value.value, ActionValue::U64 { value: 2 })
    }));
}

#[test]
fn bundled_pcss_autofocus_rejects_invalid_focus_area_before_io() {
    let store = store();
    for value in [
        ActionValue::U64 { value: 7 },
        ActionValue::String {
            value: "1,invalid,3".into(),
        },
    ] {
        let transport = Arc::new(TripwireExecutorTransport::default());
        block_on(execute_initiator_action(
            store.clone(),
            pcss_autofocus_request(
                &store,
                "autofocusLock",
                vec![ActionArgument {
                    name: "focusArea".into(),
                    value,
                }],
            ),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
        ))
        .expect_err("invalid focusArea must fail");
        assert_eq!(transport.touches(), 0, "invalid input reached transport");
    }
}

#[test]
fn bundled_pcss_autofocus_release_tolerates_d230_cleanup_response() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    transport.install_fault(fault(
        0x1016,
        Some(vec![0xd230]),
        Some(1),
        FaultMutation::FailResponse { response: 0xa002 },
    ));
    let reports = Arc::new(Reports::default());
    block_on(execute_initiator_action(
        store.clone(),
        pcss_autofocus_request(&store, "autofocusRelease", Vec::new()),
        transport.clone(),
        reports.clone(),
        Arc::new(Activities::default()),
    ))
    .expect("tolerated D230 response continues cleanup");
    assert_eq!(transport.request_count(0x1016, &[0xd230]), 1);
    assert_eq!(transport.request_count(0x1016, &[0xd21c]), 1);
    assert_eq!(transport.request_count(0x1016, &[0xd208]), 1);
    assert_eq!(transport.request_count(0x100e, &[0, 0]), 1);
    assert!(reports.0.lock().expect("reports").iter().any(|report| {
        report.property == Some(0xd230)
            && report.response_code == Some(0xa002)
            && matches!(report.outcome, StepOutcome::Tolerated)
    }));
}

#[test]
fn bundled_pcss_autofocus_branches_d208_by_focus_mode() {
    let store = store();
    for (focus_mode, expected_lock, expected_release) in [
        (0x0001u16, 0xa000u16, 0x0006u16), // MF -> instantAf / aeOffS1Off
        (0x8001u16, 0x0200u16, 0x0004u16), // AF-S -> s1On / s1Off
        (0x8002u16, 0x0200u16, 0x0004u16), // AF-C -> s1On / s1Off
    ] {
        let transport = Arc::new(EngineTransport::new(
            "wireless-tether",
            PtpFraming::Compressed,
            PtpFraming::Usb,
        ));
        transport
            .state
            .lock()
            .expect("state")
            .engine
            .apply_state_overlay(
                &serde_json::from_value(serde_json::json!({
                    "props": { "0x500a": focus_mode }
                }))
                .unwrap(),
            )
            .unwrap();
        transport.invoke_pcss_autofocus_responder(Some(2));
        block_on(execute_initiator_action(
            store.clone(),
            pcss_autofocus_request(&store, "autofocusLock", Vec::new()),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
        ))
        .expect("autofocusLock executes");
        block_on(execute_initiator_action(
            store.clone(),
            pcss_autofocus_request(&store, "autofocusRelease", Vec::new()),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
        ))
        .expect("autofocusRelease executes");
        assert_eq!(
            transport.data_writes(0x1016, &[0xd208]),
            vec![
                expected_lock.to_le_bytes().to_vec(),
                expected_release.to_le_bytes().to_vec(),
            ],
            "focusMode=0x{focus_mode:04x}"
        );
    }
}

fn engine(connection: &str) -> (Engine, u32) {
    let manifest = CameraManifest::from_yaml(&data("fuji/gfx100ii/gfx100ii.consolidated.yaml"))
        .expect("consolidated manifest loads");
    let root = unique_temp_root("ptpsim-ffi");
    let dcim = root.join("DCIM/100_FUJI");
    std::fs::create_dir_all(&dcim).expect("temp media root");
    std::fs::write(dcim.join("DSCF0001.JPG"), b"\xff\xd8ffi-test\xff\xd9").expect("test jpeg");
    let mut media = MediaStore::open(root).expect("media store");
    media.scan().expect("scan media");
    let handle = media
        .handles(ObjectQuery {
            format: Some(ptp_core::codes::format::EXIF_JPEG),
            ..Default::default()
        })
        .into_iter()
        .next()
        .expect("jpeg handle");
    let mut engine = Engine::new(manifest, media);
    engine.bind_connection(connection);
    let reply = engine.on_operation(
        &OperationRequest {
            data_phase_info: 1,
            code: ptp_core::codes::op::OPEN_SESSION,
            transaction_id: 1,
            params: vec![1],
        },
        None,
    );
    assert!(matches!(reply, Reply::Response(response) if response.code == 0x2001));
    (engine, handle)
}

#[derive(Default)]
struct Reports(Mutex<Vec<StepReport>>);

impl StepObserver for Reports {
    fn on_step(&self, report: StepReport) {
        self.0.lock().expect("reports").push(report);
    }
}

#[derive(Default)]
struct RecordingSink(Mutex<Vec<PtpDataOutput>>);

#[async_trait::async_trait]
impl PtpDataOutputSink for RecordingSink {
    async fn write(&self, output: PtpDataOutput) -> Result<(), PtpDataOutputSinkError> {
        self.0.lock().expect("sink outputs").push(output);
        Ok(())
    }
}

struct FailOnceSink(AtomicBool);

#[async_trait::async_trait]
impl PtpDataOutputSink for FailOnceSink {
    async fn write(&self, _output: PtpDataOutput) -> Result<(), PtpDataOutputSinkError> {
        if !self.0.swap(true, Ordering::SeqCst) {
            Err(PtpDataOutputSinkError::Failed {
                detail: "injected sink failure".into(),
            })
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct Activities(Mutex<Vec<ConnectionActivityEvent>>);

impl ConnectionActivityObserver for Activities {
    fn on_activity(&self, event: ConnectionActivityEvent) {
        self.0.lock().expect("activities").push(event);
    }
}

struct EngineState {
    engine: Engine,
    pending_data_out: Option<PendingDataOut>,
    replies: VecDeque<Vec<u8>>,
    operations: Vec<u16>,
    requests: Vec<(u16, Vec<u32>)>,
    data_writes: Vec<(u16, Vec<u32>, Vec<u8>)>,
    opened_channels: Vec<SocketRole>,
    calls: Vec<ExecutorCall>,
    operations_by_tid: BTreeMap<u32, u16>,
    next_tid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutorCall {
    Operation(u16),
    OperationCompleted(u16),
    OpenChannel(SocketRole),
}

struct PendingDataOut {
    request: OperationRequest,
    declared_length: Option<u64>,
    payload: Vec<u8>,
}

type DataOverride = (u16, Vec<u32>, Vec<u8>);

struct EngineTransport {
    framing: PtpFraming,
    event_framing: PtpFraming,
    state: Mutex<EngineState>,
    first_handle: u32,
    suppress_events: AtomicBool,
    fire_deadlines: AtomicBool,
    truncate_standard_data: AtomicBool,
    standard_data_total_override: Mutex<Option<u64>>,
    duplicate_single_frame_data: AtomicBool,
    data_override: Mutex<VecDeque<DataOverride>>,
    close_calls: AtomicUsize,
    reopen_calls: AtomicUsize,
}

impl EngineTransport {
    fn new(connection: &str, framing: PtpFraming, event_framing: PtpFraming) -> Self {
        let (engine, first_handle) = engine(connection);
        Self {
            framing,
            event_framing,
            state: Mutex::new(EngineState {
                engine,
                pending_data_out: None,
                replies: VecDeque::new(),
                operations: Vec::new(),
                requests: Vec::new(),
                data_writes: Vec::new(),
                opened_channels: Vec::new(),
                calls: Vec::new(),
                operations_by_tid: BTreeMap::new(),
                next_tid: 2,
            }),
            first_handle,
            suppress_events: AtomicBool::new(false),
            fire_deadlines: AtomicBool::new(false),
            truncate_standard_data: AtomicBool::new(false),
            standard_data_total_override: Mutex::new(None),
            duplicate_single_frame_data: AtomicBool::new(false),
            data_override: Mutex::new(VecDeque::new()),
            close_calls: AtomicUsize::new(0),
            reopen_calls: AtomicUsize::new(0),
        }
    }

    fn operations(&self) -> Vec<u16> {
        self.state.lock().expect("state").operations.clone()
    }

    fn requests(&self) -> Vec<(u16, Vec<u32>)> {
        self.state.lock().expect("state").requests.clone()
    }

    fn opened_channels(&self) -> Vec<SocketRole> {
        self.state.lock().expect("state").opened_channels.clone()
    }

    fn calls(&self) -> Vec<ExecutorCall> {
        self.state.lock().expect("state").calls.clone()
    }

    fn request_count(&self, operation: u16, params: &[u32]) -> usize {
        self.state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|(candidate, candidate_params)| {
                *candidate == operation && candidate_params == params
            })
            .count()
    }

    fn data_writes(&self, operation: u16, params: &[u32]) -> Vec<Vec<u8>> {
        self.state
            .lock()
            .expect("state")
            .data_writes
            .iter()
            .filter(|(candidate, candidate_params, _)| {
                *candidate == operation && candidate_params == params
            })
            .map(|(_, _, payload)| payload.clone())
            .collect()
    }

    fn first_handle(&self) -> u32 {
        self.first_handle
    }

    fn install_fault(&self, fault: FaultSpec) {
        self.state
            .lock()
            .expect("state")
            .engine
            .install_fault(fault)
            .unwrap();
    }

    fn invoke_pcss_autofocus_responder(&self, result: Option<u64>) {
        let manifest = CameraManifest::from_yaml(&data("fuji/gfx100ii/gfx100ii.consolidated.yaml"))
            .expect("consolidated manifest");
        let request = camera_config::ActionInvocationRequest {
            catalog_revision: manifest.action_catalog().revision,
            action_id: "autofocusLock".into(),
            connection: "wireless-tether".into(),
            mode: "shooting/stills".into(),
            role: camera_config::ActionRole::Responder,
            parameters: result
                .map(|value| camera_config::ActionArgument {
                    name: "result".into(),
                    value: value.into(),
                })
                .into_iter()
                .collect(),
        };
        let resolved = manifest
            .resolve_action_invocation(&request)
            .expect("responder invocation resolves");
        let mutation = resolved
            .responder_mutation
            .expect("responder mutation resolves");
        let mut state = self.state.lock().expect("state");
        let prepared = state
            .engine
            .prepare_responder_mutation(&mutation, &resolved.parameters)
            .expect("responder transition prepares");
        state
            .engine
            .apply_responder_mutation(&prepared)
            .expect("responder transition applies");
    }

    fn force_event_deadline(&self) {
        self.suppress_events.store(true, Ordering::SeqCst);
        self.fire_deadlines.store(true, Ordering::SeqCst);
    }

    fn close_calls(&self) -> usize {
        self.close_calls.load(Ordering::SeqCst)
    }

    fn reopen_calls(&self) -> usize {
        self.reopen_calls.load(Ordering::SeqCst)
    }

    fn truncate_next_standard_data(&self) {
        self.truncate_standard_data.store(true, Ordering::SeqCst);
    }

    fn override_next_standard_data_total(&self, total_length: u64) {
        *self
            .standard_data_total_override
            .lock()
            .expect("standard data total override") = Some(total_length);
    }

    fn duplicate_next_single_frame_data(&self) {
        self.duplicate_single_frame_data
            .store(true, Ordering::SeqCst);
    }

    fn queued_reply_count(&self) -> usize {
        self.state.lock().expect("state").replies.len()
    }

    fn take_queued_event(&self, code: u16) -> bool {
        self.state.lock().expect("state").engine.take_event(code)
    }

    fn override_next_data(&self, operation: u16, params: Vec<u32>, payload: Vec<u8>) {
        let mut queue = self.data_override.lock().expect("data override");
        queue.clear();
        queue.push_back((operation, params, payload));
    }

    fn queue_data_override(&self, operation: u16, params: Vec<u32>, payload: Vec<u8>) {
        self.data_override
            .lock()
            .expect("data override")
            .push_back((operation, params, payload));
    }

    fn decode(&self, frame: &[u8]) -> Result<PtpIpPacket, PtpTransportError> {
        match self.framing {
            PtpFraming::Standard => PtpIpPacket::decode(frame),
            PtpFraming::Compressed => protocol_primitives::fuji_framing::decode(frame),
            PtpFraming::Usb => protocol_primitives::usb_ptp::decode(frame),
        }
        .map_err(|error| PtpTransportError::Failed {
            detail: error.to_string(),
        })
    }

    fn encode(&self, packet: &PtpIpPacket) -> Result<Vec<u8>, PtpTransportError> {
        match self.framing {
            PtpFraming::Standard => ptp_core::encode(packet).map_err(|error| error.to_string()),
            PtpFraming::Compressed => {
                protocol_primitives::fuji_framing::encode(packet).map_err(|error| error.to_string())
            }
            PtpFraming::Usb => {
                protocol_primitives::usb_ptp::encode(packet).map_err(|error| error.to_string())
            }
        }
        .map_err(|detail| PtpTransportError::Failed { detail })
    }

    fn queue_reply(
        &self,
        state: &mut EngineState,
        request: &OperationRequest,
        reply: Reply,
    ) -> Result<(), PtpTransportError> {
        let mut queue_data = |mut payload: Vec<u8>| -> Result<(), PtpTransportError> {
            let mut data_override = self.data_override.lock().expect("data override");
            if data_override.front().is_some_and(|(operation, params, _)| {
                *operation == request.code && *params == request.params
            }) {
                payload = data_override.pop_front().expect("matched above").2;
            }
            drop(data_override);
            match self.framing {
                PtpFraming::Compressed => {
                    let frame = protocol_primitives::fuji_framing::encode_data(
                        request.code,
                        request.transaction_id,
                        &payload,
                    );
                    state.replies.push_back(frame.clone());
                    if self
                        .duplicate_single_frame_data
                        .swap(false, Ordering::SeqCst)
                    {
                        state.replies.push_back(frame);
                    }
                }
                PtpFraming::Standard => {
                    let total_length = self
                        .standard_data_total_override
                        .lock()
                        .expect("standard data total override")
                        .take()
                        .unwrap_or(payload.len() as u64);
                    state.replies.push_back(self.encode(&PtpIpPacket::StartData(
                        ptp_core::StartData {
                            transaction_id: request.transaction_id,
                            total_length,
                        },
                    ))?);
                    if !self.truncate_standard_data.swap(false, Ordering::SeqCst) {
                        state.replies.push_back(self.encode(&PtpIpPacket::EndData(
                            ptp_core::DataBlock {
                                transaction_id: request.transaction_id,
                                payload,
                            },
                        ))?);
                    }
                }
                PtpFraming::Usb => {
                    let frame = protocol_primitives::usb_ptp::encode_data(
                        request.code,
                        request.transaction_id,
                        &payload,
                    );
                    state.replies.push_back(frame.clone());
                    if self
                        .duplicate_single_frame_data
                        .swap(false, Ordering::SeqCst)
                    {
                        state.replies.push_back(frame);
                    }
                }
            }
            Ok(())
        };
        match reply {
            Reply::Response(response) => state
                .replies
                .push_back(self.encode(&PtpIpPacket::OperationResponse(response))?),
            Reply::Data { data, response } => {
                queue_data(data)?;
                state
                    .replies
                    .push_back(self.encode(&PtpIpPacket::OperationResponse(response))?);
            }
            Reply::DataStream {
                source,
                response,
                completion,
            } => {
                let data = source
                    .read_chunk(0, source.len() as usize)
                    .map_err(|error| PtpTransportError::Failed {
                        detail: error.to_string(),
                    })?;
                queue_data(data)?;
                state
                    .replies
                    .push_back(self.encode(&PtpIpPacket::OperationResponse(response))?);
                if let Some(completion) = completion {
                    state.engine.complete_stream(completion);
                }
            }
            Reply::NoResponse => {}
            Reply::Close => {
                return Err(PtpTransportError::NotConnected);
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for EngineTransport {
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        let mut state = self.state.lock().expect("state");
        let tid = state.next_tid;
        state.next_tid += 1;
        Ok(tid)
    }

    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        let packet = self.decode(&frame)?;
        let mut state = self.state.lock().expect("state");
        match packet {
            PtpIpPacket::OperationRequest(request) => {
                state.operations.push(request.code);
                state.calls.push(ExecutorCall::Operation(request.code));
                state
                    .operations_by_tid
                    .insert(request.transaction_id, request.code);
                state.requests.push((request.code, request.params.clone()));
                if request.data_phase_info == 2
                    || request.code == ptp_core::codes::op::SET_DEVICE_PROP_VALUE
                {
                    state.pending_data_out = Some(PendingDataOut {
                        request,
                        declared_length: None,
                        payload: Vec::new(),
                    });
                } else {
                    let reply = state.engine.on_operation(&request, None);
                    self.queue_reply(&mut state, &request, reply)?;
                }
            }
            PtpIpPacket::StartData(start) => {
                let pending =
                    state
                        .pending_data_out
                        .as_mut()
                        .ok_or_else(|| PtpTransportError::Failed {
                            detail: "data start without request".into(),
                        })?;
                if pending.request.transaction_id != start.transaction_id
                    || pending.declared_length.is_some()
                {
                    return Err(PtpTransportError::Failed {
                        detail: "mismatched or duplicate data start".into(),
                    });
                }
                pending.declared_length = Some(start.total_length);
            }
            PtpIpPacket::Data(data) => {
                let pending =
                    state
                        .pending_data_out
                        .as_mut()
                        .ok_or_else(|| PtpTransportError::Failed {
                            detail: "data phase without request".into(),
                        })?;
                if pending.request.transaction_id != data.transaction_id {
                    return Err(PtpTransportError::Failed {
                        detail: "mismatched data transaction".into(),
                    });
                }
                pending.payload.extend_from_slice(&data.payload);
                if !matches!(self.framing, PtpFraming::Standard) {
                    let pending = state.pending_data_out.take().expect("checked above");
                    state.data_writes.push((
                        pending.request.code,
                        pending.request.params.clone(),
                        pending.payload.clone(),
                    ));
                    let reply = state
                        .engine
                        .on_operation(&pending.request, Some(&pending.payload));
                    self.queue_reply(&mut state, &pending.request, reply)?;
                }
            }
            PtpIpPacket::EndData(data) => {
                let mut pending =
                    state
                        .pending_data_out
                        .take()
                        .ok_or_else(|| PtpTransportError::Failed {
                            detail: "data end without request".into(),
                        })?;
                if pending.request.transaction_id != data.transaction_id {
                    return Err(PtpTransportError::Failed {
                        detail: "mismatched data transaction".into(),
                    });
                }
                pending.payload.extend_from_slice(&data.payload);
                if pending.declared_length != Some(pending.payload.len() as u64) {
                    return Err(PtpTransportError::Failed {
                        detail: "standard data-out length mismatch".into(),
                    });
                }
                state.data_writes.push((
                    pending.request.code,
                    pending.request.params.clone(),
                    pending.payload.clone(),
                ));
                let reply = state
                    .engine
                    .on_operation(&pending.request, Some(&pending.payload));
                self.queue_reply(&mut state, &pending.request, reply)?;
            }
            other => {
                return Err(PtpTransportError::Failed {
                    detail: format!("unexpected client packet {other:?}"),
                });
            }
        }
        Ok(())
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        let mut state = self.state.lock().expect("state");
        let frame = state
            .replies
            .pop_front()
            .ok_or_else(|| PtpTransportError::Failed {
                detail: "response queue empty".into(),
            })?;
        if let PtpIpPacket::OperationResponse(response) = self.decode(&frame)? {
            if let Some(operation) = state.operations_by_tid.remove(&response.transaction_id) {
                state
                    .calls
                    .push(ExecutorCall::OperationCompleted(operation));
            }
        }
        Ok(frame)
    }

    async fn next_event_frame(&self, event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        if self.suppress_events.load(Ordering::SeqCst) {
            return futures::future::pending().await;
        }
        let mut state = self.state.lock().expect("state");
        if !state.engine.take_event(event_code) {
            return Err(PtpTransportError::Failed {
                detail: format!("event {event_code:#06x} is not queued"),
            });
        }
        let event = PtpIpPacket::Event(ptp_core::EventPacket {
            code: event_code,
            transaction_id: 0,
            params: Vec::new(),
        });
        match self.event_framing {
            PtpFraming::Standard => ptp_core::encode(&event).map_err(|error| error.to_string()),
            PtpFraming::Compressed => {
                protocol_primitives::fuji_framing::encode(&event).map_err(|error| error.to_string())
            }
            PtpFraming::Usb => {
                protocol_primitives::usb_ptp::encode(&event).map_err(|error| error.to_string())
            }
        }
        .map_err(|detail| PtpTransportError::Failed { detail })
    }

    async fn open_channel(&self, role: SocketRole) -> Result<(), PtpTransportError> {
        let mut state = self.state.lock().expect("state");
        state.opened_channels.push(role);
        state.calls.push(ExecutorCall::OpenChannel(role));
        Ok(())
    }

    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        self.close_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        self.reopen_calls.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock().expect("state");
        state.next_tid = 2;
        let request = OperationRequest {
            data_phase_info: 1,
            code: ptp_core::codes::op::OPEN_SESSION,
            transaction_id: 1,
            params: vec![1],
        };
        match state.engine.on_operation(&request, None) {
            Reply::Response(response) => Ok(PtpSessionOpenResult {
                transaction_id: response.transaction_id,
                response_code: response.code,
                response_params: response.params,
            }),
            other => Err(PtpTransportError::Failed {
                detail: format!("unexpected reopen reply {other:?}"),
            }),
        }
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        if ms == 5_000 && self.fire_deadlines.load(Ordering::SeqCst) {
            Ok(())
        } else if ms >= 5_000 {
            futures::future::pending().await
        } else {
            Ok(())
        }
    }
}

#[test]
fn real_gfx_cold_entry_runs_in_manifest_wire_order() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let reports = Arc::new(Reports::default());
    let activities = Arc::new(Activities::default());

    let outcome = block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        reports.clone(),
        activities.clone(),
        Vec::<PtpRuntimeValue>::new(),
    ))
    .expect("cold entry succeeds");

    assert_eq!(
        transport.operations(),
        vec![0x1016, 0x1016, 0x1015, 0x1016, 0x902b, 0x902b, 0x902b, 0x902b, 0x101c,]
    );
    assert_eq!(
        transport.opened_channels(),
        vec![SocketRole::Event, SocketRole::LiveView]
    );
    assert!(matches!(
        transport.calls().as_slice(),
        [
            ..,
            ExecutorCall::Operation(0x101c),
            ExecutorCall::OperationCompleted(0x101c),
            ExecutorCall::OpenChannel(SocketRole::Event),
            ExecutorCall::OpenChannel(SocketRole::LiveView)
        ]
    ));
    assert_eq!(outcome.steps_run, 7);
    assert_eq!(reports.0.lock().expect("reports").len(), 14);
    assert!(activities.0.lock().expect("activities").is_empty());
}

#[test]
fn rejected_action_invocations_never_touch_the_transport_or_observers() {
    let store = store();
    let base = action_request(
        &store,
        "wireless-tether",
        ActionVerb::GetObject,
        vec![PtpRuntimeValue {
            key: "handle".into(),
            value: 1,
        }],
    );
    let cases = [
        (
            {
                let mut request = base.clone();
                request.catalog_revision = "stale".into();
                request
            },
            "staleCatalogRevision",
        ),
        (
            {
                let mut request = base.clone();
                request.connection = "app".into();
                request
            },
            "wrongMode",
        ),
        (
            {
                let mut request = base.clone();
                request.role = ActionRole::Responder;
                request
            },
            "wrongRole",
        ),
        (
            {
                let mut request = base.clone();
                request.parameters.push(ActionArgument {
                    name: "handle".into(),
                    value: ActionValue::U64 { value: 2 },
                });
                request
            },
            "duplicateParameter",
        ),
        (
            {
                let mut request = base.clone();
                request.parameters.clear();
                request
            },
            "missingParameter",
        ),
        (
            {
                let mut request = base;
                request.parameters.push(ActionArgument {
                    name: "extra".into(),
                    value: ActionValue::U64 { value: 2 },
                });
                request
            },
            "extraParameter",
        ),
    ];

    for (request, expected_code) in cases {
        let transport = Arc::new(TripwireExecutorTransport::default());
        let reports = Arc::new(Reports::default());
        let activities = Arc::new(Activities::default());
        let error = block_on(execute_initiator_action(
            Arc::clone(&store),
            request,
            transport.clone(),
            reports.clone(),
            activities.clone(),
        ))
        .expect_err("catalog rejection must precede execution");
        assert!(
            matches!(error, PtpExecutorError::ActionRejected { ref code, .. } if code == expected_code),
            "expected {expected_code}, got {error:?}"
        );
        assert_eq!(transport.touches(), 0, "{expected_code}");
        assert!(reports.0.lock().expect("reports").is_empty());
        assert!(activities.0.lock().expect("activities").is_empty());
    }
}

#[test]
fn real_gfx_autofocus_runs_event_then_poll_in_rust() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    let before = transport.operations().len();

    let outcome = block_on(run_initiator_action(
        store(),
        "app".into(),
        ActionVerb::AutofocusLock,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: "afArea".into(),
            value: 0x0906_0403,
        }],
    ))
    .expect("autofocus action succeeds");

    let requests = transport.requests();
    let af_requests = &requests[before..];
    assert_eq!(af_requests[0], (0x9026, vec![0x0906_0403]));
    assert!(
        af_requests[1..]
            .iter()
            .all(|request| *request == (0x1015, vec![0xd212])),
        "app autofocusLock must poll 0xD212 after 0xC005, never direct 0xD209: {af_requests:?}"
    );
    assert!(
        !af_requests
            .iter()
            .any(|request| *request == (0x1015, vec![0xd209])),
        "direct GetDevicePropValue(0xD209) must not be issued: {af_requests:?}"
    );
    assert!(
        af_requests.len() >= 3,
        "AF polls 0xD212 until 0xD209 settles: {af_requests:?}"
    );
    assert!(outcome.steps_run >= 2);
}

#[test]
fn real_gfx_autofocus_resolves_failure_from_d212_without_polling_d209() {
    use protocol_primitives::quirk::{record_stream, RecordStreamLayout};

    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    let before = transport.requests().len();

    // Model pre-settle (0xD209 = 0) on poll 1 and AF failure (0xD209 = 2) on
    // poll 2 inside 0xD212 (#723).
    transport.queue_data_override(
        0x1015,
        vec![0xd212],
        record_stream(&[(0xd209, 0)], &RecordStreamLayout::D212).expect("encode idle 0xD212"),
    );
    transport.queue_data_override(
        0x1015,
        vec![0xd212],
        record_stream(&[(0xd209, 2)], &RecordStreamLayout::D212).expect("encode failure 0xD212"),
    );

    let outcome = block_on(run_initiator_action(
        store(),
        "app".into(),
        ActionVerb::AutofocusLock,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: "afArea".into(),
            value: 0x0403_0d01,
        }],
    ))
    .expect("autofocusLock resolves terminal failure (0xD209 = 2) from 0xD212");

    let requests = transport.requests();
    let af_requests = &requests[before..];
    assert_eq!(
        af_requests,
        &[
            (0x9026, vec![0x0403_0d01]),
            (0x1015, vec![0xd212]),
            (0x1015, vec![0xd212]),
        ]
    );
    assert!(outcome.steps_run >= 2);
}

#[test]
fn uncaptured_scalar_get_seeds_a_later_event_predicate() {
    let store = store_with_uncaptured_scalar_event_predicate();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");

    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::Shutter,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("event predicate sees the prior uncaptured property read");
}

#[test]
fn composite_poll_populates_manifest_declared_member_scope() {
    let store = store_with_composite_poll_action();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    let reads_before = transport.request_count(0x1015, &[0xd212]);

    let outcome = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::Shutter,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("record-stream polling stays inside the Rust executor");
    assert!(outcome.steps_run > 0);
    assert_eq!(
        transport.request_count(0x1015, &[0xd212]) - reads_before,
        1,
        "the declared D209 member satisfies the composite predicate on its first poll"
    );
}

#[test]
fn composite_poll_surfaces_skipped_member_through_step_observer() {
    let store = store_with_composite_poll_action();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    transport.override_next_data(
        0x1015,
        vec![0xd212],
        vec![
            0x02, 0x00, // count
            0xff, 0x5f, 0xef, 0xbe, 0xad, 0xde, // undeclared fixed member
            0x09, 0xd2, 0x00, 0x00, 0x00, 0x00, // declared predicate member
        ],
    );
    let reports = Arc::new(Reports::default());

    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::Shutter,
        transport,
        reports.clone(),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("record-stream drift remains recoverable");

    assert!(reports.0.lock().expect("reports").iter().any(|report| {
        report.property == Some(0xd212)
            && matches!(report.outcome, StepOutcome::Tolerated)
            && report
                .error
                .as_ref()
                .is_some_and(|detail| detail.contains("0x5fff") && detail.contains("0xdeadbeef"))
    }));
}

#[test]
fn await_deadline_covers_the_pending_event_pull() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    transport.force_event_deadline();

    let error = block_on(run_initiator_action(
        store(),
        "app".into(),
        ActionVerb::AutofocusLock,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: "afArea".into(),
            value: 0x0906_0403,
        }],
    ))
    .expect_err("event wait reaches the step budget");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed {
            kind: camera_protocol_ffi::ExecutorStepFailureKind::DeadlineExceeded,
            ..
        }
    ));
}

#[test]
fn match_aware_event_delivery_preserves_unrelated_events() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");

    block_on(async {
        for request in [
            OperationRequest {
                data_phase_info: 1,
                code: 0x100e,
                transaction_id: 100,
                params: vec![0, 0],
            },
            OperationRequest {
                data_phase_info: 1,
                code: 0x9026,
                transaction_id: 101,
                params: vec![0x0906_0403],
            },
        ] {
            let frame = transport
                .encode(&PtpIpPacket::OperationRequest(request))
                .expect("encode request");
            transport
                .send_command_frame(frame)
                .await
                .expect("send request");
        }
        transport
            .next_event_frame(0xc005)
            .await
            .expect("select autofocus event");
    });

    assert!(transport.take_queued_event(0xc001));
}

#[test]
fn real_image_transfer_to_live_view_transition_stays_in_session() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let store = store();
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");

    let outcome = block_on(run_mode_entry(
        store,
        "app".into(),
        Some("image-transfer".into()),
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: "openCaptureTxId".into(),
            value: 10,
        }],
    ))
    .expect("in-session transition succeeds");
    assert_eq!(outcome.steps_run, 7);
    assert_eq!(transport.close_calls(), 0);
    assert_eq!(transport.reopen_calls(), 0);
}

#[test]
fn tolerated_close_response_does_not_skip_reopen_lifecycle() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let store = store_with_tolerant_reopen();
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    transport.install_fault(fault(
        ptp_core::codes::op::CLOSE_SESSION,
        None,
        Some(1),
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let reports = Arc::new(Reports::default());

    block_on(run_mode_entry(
        store,
        "app".into(),
        Some("image-transfer".into()),
        "shooting/stills".into(),
        transport.clone(),
        reports.clone(),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("tolerant session responses preserve lifecycle");
    assert_eq!(transport.close_calls(), 1);
    assert_eq!(transport.reopen_calls(), 1);
    assert!(reports.0.lock().expect("reports").iter().any(|report| {
        report.verb == "reopenSession"
            && matches!(report.outcome, StepOutcome::Tolerated)
            && report.response_code != Some(0x2001)
    }));
}

#[test]
fn outer_reestablishment_entry_runs_only_its_exit_steps() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let store = store();
    let source = block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("shooting entry succeeds");
    let open_capture_txid = source
        .scope
        .iter()
        .find(|value| value.key == "openCaptureTxId")
        .expect("cold entry captures open-capture transaction")
        .value
        .as_u64()
        .expect("transaction capture is numeric");
    let runtime_scope = source
        .scope
        .into_iter()
        .map(|value| PtpRuntimeValue {
            key: value.key,
            value: value.value.as_u64().expect("entry scope is numeric"),
        })
        .collect();

    let outcome = block_on(run_mode_reestablishment_exit(
        store,
        "app".into(),
        Some("shooting/stills".into()),
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        runtime_scope,
    ))
    .expect("outer transition exit succeeds");
    assert!(outcome.steps_run > 0);
    assert_eq!(
        transport.request_count(0x1018, &[open_capture_txid as u32]),
        1,
        "TerminateOpenCapture consumes the captured 0x101c transaction"
    );
}

#[test]
fn unknown_plan_fails_typed_before_io() {
    let unknown = block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "missing".into(),
        Arc::new(PendingTransport),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("unknown entry fails");
    assert!(matches!(unknown, PtpExecutorError::UnknownPlan { .. }));
}

#[test]
fn selected_object_preparation_returns_transfer_bindings() {
    let store = store();
    let projection = store
        .selected_object_transfer("app".into())
        .expect("projection query")
        .expect("app projection");
    let handle_slot = projection.params[0].clone();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");

    let handle = transport.first_handle();
    let outcome = block_on(run_selected_object_preparation(
        store,
        "app".into(),
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: handle_slot,
            value: handle as u64,
        }],
    ))
    .expect("selected-object preparation succeeds");

    assert!(
        outcome
            .scope
            .iter()
            .any(|value| value.key == projection.transfer_size_slot && value.value > 0),
        "scope: {:?}",
        outcome
            .scope
            .iter()
            .map(|value| (&value.key, value.value.as_u64()))
            .collect::<Vec<_>>()
    );
    assert!(outcome
        .scope
        .iter()
        .any(|value| value.key == projection.chunk_size_slot && value.value > 0));
    assert!(!outcome.outputs.is_empty());
}

#[test]
fn real_import_action_captures_collection_then_chunks_each_object() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");

    let outcome = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::ImportObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("import action succeeds");

    assert!(outcome
        .collections
        .iter()
        .any(|collection| !collection.values.is_empty()));
    assert!(outcome
        .outputs
        .iter()
        .any(|output| output.operation == 0x101b && !output.payload.is_empty()));
}

#[test]
fn raw_usb_device_info_action_runs_over_usb_framing() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "usb",
        PtpFraming::Usb,
        PtpFraming::Usb,
    ));

    let outcome = block_on(run_initiator_action(
        store,
        "usb".into(),
        ActionVerb::ReadDeviceInfo,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("raw USB DeviceInfo action executes");

    assert_eq!(outcome.steps_run, 1);
    assert_eq!(transport.operations(), [0x1001]);
    assert_eq!(transport.request_count(0x1001, &[]), 1);
}

#[test]
fn ordinary_action_sink_receives_completed_outputs_in_wire_order() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    let sink = Arc::new(RecordingSink::default());

    let outcome = block_on(run_initiator_action_to_sink(
        store,
        "app".into(),
        ActionVerb::ImportObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        sink.clone(),
        Vec::new(),
    ))
    .expect("import action succeeds");

    assert!(outcome.outputs.is_empty(), "sink owns ordinary outputs");
    let outputs = sink.0.lock().expect("sink outputs");
    assert!(!outputs.is_empty());
    assert_eq!(outputs[0].operation, 0x1015, "enumeration arrives first");
    assert!(outputs
        .iter()
        .any(|output| output.operation == 0x101b && !output.payload.is_empty()));
    assert!(outputs
        .windows(2)
        .all(|pair| pair[0].transaction_id < pair[1].transaction_id));
}

#[test]
fn ordinary_sink_failure_leaves_command_session_synchronized() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");

    let error = block_on(run_initiator_action_to_sink(
        store.clone(),
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Arc::new(FailOnceSink(AtomicBool::new(false))),
        Vec::new(),
    ))
    .expect_err("sink failure reaches the caller");
    let PtpExecutorError::StepFailed {
        detail, context, ..
    } = error
    else {
        panic!("expected correlated step failure")
    };
    assert!(detail.contains("injected sink failure"));
    assert!(context
        .iter()
        .any(|value| value.key == "operation" && value.value == "0x1015"));
    assert!(context
        .iter()
        .any(|value| value.key == "response" && value.value == "0x2001"));
    assert!(context.iter().any(|value| value.key == "transactionId"));

    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("next transaction succeeds after completed-response sink failure");
}

#[test]
fn malformed_collection_capture_fails_before_iteration() {
    let store = store_without_decode_retry();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    let mut malformed = 2_u32.to_le_bytes().to_vec();
    malformed.extend_from_slice(&7_u32.to_le_bytes());
    transport.override_next_data(0x1015, vec![0xd621], malformed);

    let error = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("truncated u32 array fails loud");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("decode u32 array")
    ));
}

#[test]
fn collection_capture_rejects_trailing_bytes() {
    let store = store_without_decode_retry();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    let mut malformed = 1_u32.to_le_bytes().to_vec();
    malformed.extend_from_slice(&7_u32.to_le_bytes());
    malformed.push(0xff);
    transport.override_next_data(0x1015, vec![0xd621], malformed);

    let error = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("trailing bytes after a u32 array fail loud");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("trailing bytes")
    ));
}

#[test]
fn collection_capture_rejects_over_ceiling_count_before_payload_allocation() {
    let store = store_without_decode_retry();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    transport.override_next_data(0x1015, vec![0xd621], (100_001_u32).to_le_bytes().to_vec());

    let error = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("an over-ceiling header fails before reading array values");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("exceeds 100000")
    ));
}

#[test]
fn wireless_tether_enumeration_captures_send_op_collection() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    transport
        .state
        .lock()
        .expect("state")
        .engine
        .configure_standard_object_queue("wireless-tether", 1)
        .expect("queue config");

    block_on(run_initiator_action(
        store.clone(),
        "wireless-tether".into(),
        ActionVerb::Shutter,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("shutter feeds the standard object queue");

    let outcome = block_on(run_initiator_action(
        store,
        "wireless-tether".into(),
        ActionVerb::EnumerateObjects,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("standard GetObjectHandles collection capture succeeds");

    assert!(outcome.collections.iter().any(|collection| {
        collection.key == "objectHandles"
            && collection.values == vec![u64::from(transport.first_handle())]
    }));
}

#[test]
fn malformed_send_op_collection_capture_fails_loud() {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    transport
        .state
        .lock()
        .expect("state")
        .engine
        .configure_standard_object_queue("wireless-tether", 1)
        .expect("queue config");
    let mut malformed = 2_u32.to_le_bytes().to_vec();
    malformed.extend_from_slice(&transport.first_handle().to_le_bytes());
    transport.override_next_data(0x1007, vec![u32::MAX, 0], malformed);

    let error = block_on(run_initiator_action(
        store,
        "wireless-tether".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("truncated sendOp u32 array fails loud");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("decode u32 array")
    ));
}

#[test]
fn collection_iteration_limit_fails_before_any_element_body() {
    let store = store_without_decode_retry();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    let mut oversized = 100_001_u32.to_le_bytes().to_vec();
    for handle in 0..100_001_u32 {
        oversized.extend_from_slice(&handle.to_le_bytes());
    }
    transport.override_next_data(0x1015, vec![0xd621], oversized);

    let before = transport.operations().len();
    let error = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::ImportObjects,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("collection cap fails loud");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("count 100001 exceeds 100000")
    ));
    assert!(!transport.operations()[before..].contains(&0x1008));
}

fn import_with_enumeration_fault(response: u16) -> (Result<(), PtpExecutorError>, usize) {
    let store = store();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    transport.install_fault(fault(
        0x1015,
        Some(vec![0xd621]),
        Some(1),
        FaultMutation::FailResponse { response },
    ));
    let result = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::ImportObjects,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .map(|_| ());
    let attempts = transport.request_count(0x1015, &[0xd621]);
    (result, attempts)
}

#[test]
fn manifest_selected_response_retries_the_enumeration_sequence() {
    let (result, attempts) = import_with_enumeration_fault(0x2019);
    result.expect("selected transient response retries");
    assert_eq!(attempts, 2);
}

#[test]
fn exhausted_retry_can_be_tolerated_only_by_its_outer_step() {
    let store = store_with_tolerant_prime_retry();
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("cold entry succeeds");
    transport.install_fault(fault(
        0x9022,
        None,
        Some(3),
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let reports = Arc::new(Reports::default());

    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::Shutter,
        transport.clone(),
        reports.clone(),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("outer retry tolerance accepts the exhausted selected response");
    assert_eq!(transport.request_count(0x9022, &[]), 3);
    assert!(reports.0.lock().expect("reports").iter().any(|report| {
        report.verb == "retry" && matches!(report.outcome, StepOutcome::Tolerated)
    }));
}

#[test]
fn unselected_response_fails_without_retry() {
    let (result, attempts) = import_with_enumeration_fault(0x2005);
    assert!(matches!(result, Err(PtpExecutorError::StepFailed { .. })));
    assert_eq!(attempts, 1);
}

fn enumerate_with_truncated_d212(
    store: Arc<ConfigStore>,
    truncated_reads: u32,
) -> (Result<(), PtpExecutorError>, usize, Arc<Reports>) {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    let entry_reads = transport.request_count(0x1015, &[0xd212]);
    transport.install_fault(fault(
        0x1015,
        Some(vec![0xd212]),
        Some(truncated_reads),
        FaultMutation::TruncateData {
            keep: 4,
            terminate: false,
        },
    ));
    let reports = Arc::new(Reports::default());
    let result = block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport.clone(),
        reports.clone(),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .map(|_| ());
    let action_reads = transport.request_count(0x1015, &[0xd212]) - entry_reads;
    (result, action_reads, reports)
}

#[test]
fn selected_decode_failure_retries_the_enumeration_sequence() {
    let (result, d212_reads, reports) = enumerate_with_truncated_d212(store(), 1);
    result.expect("selected transient decode failure retries");
    // Attempt one dies on its first truncated D212 read; attempt two completes
    // both tolerant D212 reads of the priming sequence.
    assert_eq!(d212_reads, 3);
    assert!(reports.0.lock().expect("reports").iter().any(|report| {
        report.verb == "retry"
            && report.attempts == 1
            && matches!(report.outcome, StepOutcome::Succeeded)
    }));
}

#[test]
fn exhausted_decode_retry_fails_loud_with_the_decode_detail() {
    let (result, d212_reads, _) = enumerate_with_truncated_d212(store(), u32::MAX);
    assert!(matches!(
        result,
        Err(PtpExecutorError::StepFailed { ref detail, .. })
            if detail.contains("unexpected end of input")
    ));
    // Every attempt of the maxAttempts: 5 budget dies on its first D212 read.
    assert_eq!(d212_reads, 5);
}

#[test]
fn unselected_decode_failure_fails_without_retry() {
    let (result, d212_reads, _) = enumerate_with_truncated_d212(store_without_decode_retry(), 1);
    assert!(matches!(
        result,
        Err(PtpExecutorError::StepFailed { ref detail, .. })
            if detail.contains("unexpected end of input")
    ));
    assert_eq!(d212_reads, 1);
}

#[test]
fn transport_failure_is_not_selected_by_a_decode_retry() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store().clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    transport.install_fault(fault(
        0x9050,
        None,
        None,
        FaultMutation::Close {
            stage: FaultStage::Command,
        },
    ));
    let error = block_on(run_initiator_action(
        store(),
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("transport failure escapes the decode-selecting retry");
    assert!(matches!(error, PtpExecutorError::StepFailed { .. }));
    assert_eq!(transport.request_count(0x9050, &[]), 1);
}

#[test]
fn standard_framing_runs_the_same_real_plan() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Standard,
        PtpFraming::Usb,
    ));
    let outcome = block_on(run_mode_entry(
        store_with_standard_app_framing(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("standard-framed cold entry succeeds");

    assert_eq!(outcome.steps_run, 7);
    assert_eq!(transport.operations().len(), 9);
}

#[test]
fn standard_framing_rejects_a_truncated_data_phase() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Standard,
        PtpFraming::Usb,
    ));
    transport.truncate_next_standard_data();
    let error = block_on(run_mode_entry(
        store_with_app_probe("standard"),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("missing EndData fails loud");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("incomplete standard data phase")
    ));
}

#[test]
fn standard_framing_rejects_a_maximum_declared_data_phase_before_allocation() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Standard,
        PtpFraming::Usb,
    ));
    transport.override_next_standard_data_total(u64::MAX);
    let error = block_on(run_mode_entry(
        store_with_app_probe("standard"),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("an impossible declared data phase fails before allocation");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("declared data length 18446744073709551615 exceeds cap")
    ));
    assert_eq!(transport.queued_reply_count(), 2);
}

#[test]
fn standard_framing_rejects_a_declared_data_phase_above_the_cap() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Standard,
        PtpFraming::Usb,
    ));
    transport.override_next_standard_data_total(512 * 1024 * 1024 + 1);
    let error = block_on(run_mode_entry(
        store_with_app_probe("standard"),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("a declared data phase above the cap fails before allocation");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("declared data length 536870913 exceeds cap")
    ));
    assert_eq!(transport.queued_reply_count(), 2);
}

#[test]
fn standard_framing_rejects_data_past_the_declared_length() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Standard,
        PtpFraming::Usb,
    ));
    transport.override_next_standard_data_total(0);
    let error = block_on(run_mode_entry(
        store_with_app_probe("standard"),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("data beyond the declared length fails before the response");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("payload exceeds declared length")
    ));
    assert_eq!(transport.queued_reply_count(), 1);
}

#[test]
fn compressed_framing_rejects_a_second_data_frame() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    transport.duplicate_next_single_frame_data();
    let error = block_on(run_mode_entry(
        store_with_app_probe("compressed"),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("a second compressed data frame fails before the response");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("duplicate data frame for single-frame framing")
    ));
    assert_eq!(transport.queued_reply_count(), 1);
}

#[test]
fn usb_framing_rejects_a_second_data_frame() {
    let store = store_with_app_probe("usb");
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Usb,
        PtpFraming::Usb,
    ));
    transport.duplicate_next_single_frame_data();
    let error = block_on(run_mode_entry(
        store,
        "app".into(),
        None,
        "shooting/stills".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("a second USB data frame fails before the response");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed { ref detail, .. }
            if detail.contains("duplicate data frame for single-frame framing")
    ));
    assert_eq!(transport.queued_reply_count(), 1);
}

#[test]
fn ptp_spans_emit_the_shared_activity_stream() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    let reports = Arc::new(Reports::default());
    let activities = Arc::new(Activities::default());
    block_on(run_mode_entry(
        store_with_cold_entry_activities(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport,
        reports.clone(),
        activities.clone(),
        Vec::new(),
    ))
    .expect("activity-authored cold entry succeeds");

    let events = activities.0.lock().expect("activities");
    assert!(matches!(
        events.as_slice(),
        [
            ConnectionActivityEvent::Started { id: first, .. },
            ConnectionActivityEvent::Succeeded { .. },
            ConnectionActivityEvent::Started { id: second, .. },
            ConnectionActivityEvent::Succeeded { .. },
        ] if first == "camera.test.bootstrap" && second == "camera.test.stream"
    ));
    let reports = reports.0.lock().expect("reports");
    assert_eq!(
        reports[0].activity_id.as_deref(),
        Some("camera.test.bootstrap")
    );
    let stream_report = reports
        .iter()
        .find(|report| report.step_path.starts_with("steps[5]."))
        .expect("first stream-channel step is reported");
    assert_eq!(
        stream_report.activity_id.as_deref(),
        Some("camera.test.stream")
    );
}

#[test]
fn ptp_retry_reports_typed_empty_context_and_terminal_count() {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    transport.install_fault(fault(
        0x1016,
        Some(vec![0xdf01]),
        Some(1),
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let activities = Arc::new(Activities::default());

    block_on(run_mode_entry(
        store_with_cold_entry_activity_retry(),
        "app".into(),
        None,
        "shooting/stills".into(),
        transport,
        Arc::new(Reports::default()),
        activities.clone(),
        Vec::new(),
    ))
    .expect("the manifest-selected PTP response retries once");

    let retry = ConnectionActivityRetry {
        ordinal: 2,
        limit: 2,
        failure: ConnectionActivityFailure {
            kind: ExecutorStepFailureKind::Other,
            context: vec![],
        },
    };
    let events = activities.0.lock().expect("activities");
    assert!(events.contains(&ConnectionActivityEvent::Retrying {
        id: "camera.test.bootstrap".into(),
        version: 1,
        retry: retry.clone(),
    }));
    assert!(events.contains(&ConnectionActivityEvent::Succeeded {
        id: "camera.test.bootstrap".into(),
        version: 1,
        summary: ConnectionActivityTerminalSummary {
            retry_count: 1,
            last_retry: Some(retry),
        },
    }));
}

#[test]
fn dropping_a_pending_walk_cancels_the_active_activity_once() {
    let activities = Arc::new(Activities::default());
    let mut future = Box::pin(run_mode_entry(
        store_with_cold_entry_activities(),
        "app".into(),
        None,
        "shooting/stills".into(),
        Arc::new(PendingTransport),
        Arc::new(Reports::default()),
        activities.clone(),
        Vec::new(),
    ));
    let waker = futures::task::noop_waker();
    let mut context = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
    drop(future);

    let events = activities.0.lock().expect("activities");
    assert!(matches!(
        events.as_slice(),
        [
            ConnectionActivityEvent::Started { .. },
            ConnectionActivityEvent::Cancelled { .. }
        ]
    ));
}

#[test]
fn ptp_ip_session_uses_manifest_framing_and_live_transaction_sequence() {
    use ptp_core::codes::{op, resp};

    for (connection, store, framing) in [
        (
            "app",
            store_with_standard_app_framing(),
            PtpFraming::Standard,
        ),
        ("wireless-tether", store(), PtpFraming::Compressed),
    ] {
        let transport = Arc::new(EngineTransport::new(connection, framing, framing));
        {
            let mut state = transport.state.lock().unwrap();
            state.engine.clear_session_after_transport_end();
            state.next_tid = 1;
        }

        let opened = block_on(open_ptp_ip_session(
            store.clone(),
            connection.into(),
            transport.clone(),
        ))
        .expect("OpenSession");
        let closed = block_on(close_ptp_ip_session(
            store,
            connection.into(),
            transport.clone(),
        ))
        .expect("CloseSession");

        assert_eq!((opened.txn, opened.response_code), (1, resp::OK));
        assert_eq!((closed.txn, closed.response_code), (2, resp::OK));
        assert_eq!(
            transport.operations(),
            vec![op::OPEN_SESSION, op::CLOSE_SESSION]
        );
        assert_eq!(transport.request_count(op::OPEN_SESSION, &[1]), 1);
        assert_eq!(transport.request_count(op::CLOSE_SESSION, &[]), 1);
        assert_eq!(transport.queued_reply_count(), 0);
        assert_eq!(transport.close_calls(), 0);
        assert_eq!(transport.reopen_calls(), 0);
        assert!(transport.opened_channels().is_empty());
    }
}

#[test]
fn ptp_ip_session_rejects_an_existing_session_without_recovery() {
    use ptp_core::codes::{op, resp};

    let transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Compressed,
    ));
    let error = block_on(open_ptp_ip_session(
        store(),
        "wireless-tether".into(),
        transport.clone(),
    ))
    .unwrap_err();

    assert!(matches!(
        error,
        PtpIpSessionError::Rejected {
            transaction_id: 2,
            response_code: resp::SESSION_ALREADY_OPEN,
            ..
        }
    ));
    assert_eq!(transport.operations(), vec![op::OPEN_SESSION]);
    assert_eq!(transport.close_calls(), 0);
    assert_eq!(transport.reopen_calls(), 0);
}

#[test]
fn ptp_ip_session_rejects_a_response_for_another_transaction() {
    let transport = Arc::new(EngineTransport::new(
        "wireless-tether",
        PtpFraming::Compressed,
        PtpFraming::Compressed,
    ));
    let stale = PtpIpPacket::OperationResponse(ptp_core::OperationResponse {
        code: ptp_core::codes::resp::OK,
        transaction_id: 1,
        params: vec![],
    });
    transport
        .state
        .lock()
        .unwrap()
        .replies
        .push_back(transport.encode(&stale).unwrap());
    let error = block_on(close_ptp_ip_session(
        store(),
        "wireless-tether".into(),
        transport.clone(),
    ))
    .unwrap_err();

    assert!(matches!(
        error,
        PtpIpSessionError::TransactionMismatch {
            expected: 2,
            actual: 1,
        }
    ));
    assert_eq!(transport.queued_reply_count(), 1);
}

#[test]
fn ptp_ip_session_deadline_drops_the_pending_command_read() {
    let dropped = Arc::new(AtomicBool::new(false));
    let error = block_on(open_ptp_ip_session(
        store(),
        "wireless-tether".into(),
        Arc::new(WholeStepDeadlineTransport {
            deadline_ms: 10_000,
            pending_read_dropped: dropped.clone(),
        }),
    ))
    .unwrap_err();

    assert!(matches!(
        error,
        PtpIpSessionError::Transport {
            error: PtpTransportError::Timeout { .. },
        }
    ));
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn ptp_ip_session_rejects_incompatible_manifest_connections_before_io() {
    let transport = Arc::new(TripwireExecutorTransport::default());
    let store = store();
    let unknown = block_on(open_ptp_ip_session(
        store.clone(),
        "missing".into(),
        transport.clone(),
    ));
    assert!(matches!(
        unknown,
        Err(PtpIpSessionError::UnknownConnection { .. })
    ));
    for connection in ["usb", "usb-passthrough"] {
        let unsupported = block_on(close_ptp_ip_session(
            store.clone(),
            connection.into(),
            transport.clone(),
        ));
        assert!(matches!(
            unsupported,
            Err(PtpIpSessionError::UnsupportedConnection { .. })
        ));
    }
    assert_eq!(transport.touches(), 0);
}

enum FailureMode {
    Transport,
    Deadline,
}

struct FailingTransport(FailureMode);

struct PendingTransport;

struct WholeStepDeadlineTransport {
    deadline_ms: u32,
    pending_read_dropped: Arc<AtomicBool>,
}

struct DropSignal(Arc<AtomicBool>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for WholeStepDeadlineTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        Ok(2)
    }
    async fn send_command_frame(&self, _frame: Vec<u8>) -> Result<(), PtpTransportError> {
        Ok(())
    }
    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        let _signal = DropSignal(self.pending_read_dropped.clone());
        futures::future::pending().await
    }
    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        unreachable!()
    }
    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        unreachable!()
    }
    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        unreachable!()
    }
    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        if ms == self.deadline_ms {
            Ok(())
        } else {
            futures::future::pending().await
        }
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for PendingTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        futures::future::pending().await
    }
    async fn send_command_frame(&self, _frame: Vec<u8>) -> Result<(), PtpTransportError> {
        futures::future::pending().await
    }
    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        futures::future::pending().await
    }
    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        futures::future::pending().await
    }
    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        futures::future::pending().await
    }
    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        futures::future::pending().await
    }
    async fn sleep(&self, _ms: u32) -> Result<(), PtpTransportError> {
        futures::future::pending().await
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for FailingTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        match self.0 {
            FailureMode::Transport => Err(PtpTransportError::Failed {
                detail: "injected".into(),
            }),
            FailureMode::Deadline => futures::future::pending().await,
        }
    }
    async fn send_command_frame(&self, _frame: Vec<u8>) -> Result<(), PtpTransportError> {
        unreachable!()
    }
    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        unreachable!()
    }
    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        unreachable!()
    }
    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        unreachable!()
    }
    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        unreachable!()
    }
    async fn sleep(&self, _ms: u32) -> Result<(), PtpTransportError> {
        match self.0 {
            FailureMode::Transport => futures::future::pending().await,
            FailureMode::Deadline => Ok(()),
        }
    }
}

fn first_step_error(mode: FailureMode) -> PtpExecutorError {
    block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        Arc::new(FailingTransport(mode)),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("first step fails")
}

#[test]
fn transport_failure_is_not_swallowed_by_a_tolerant_step() {
    assert!(matches!(
        first_step_error(FailureMode::Transport),
        PtpExecutorError::StepFailed {
            kind: camera_protocol_ffi::ExecutorStepFailureKind::Other,
            ..
        }
    ));
}

#[test]
fn per_verb_deadline_is_typed() {
    assert!(matches!(
        first_step_error(FailureMode::Deadline),
        PtpExecutorError::StepFailed {
            kind: camera_protocol_ffi::ExecutorStepFailureKind::DeadlineExceeded,
            ..
        }
    ));
}

#[test]
fn aggregate_step_deadline_cancels_the_pending_foreign_read() {
    let dropped = Arc::new(AtomicBool::new(false));
    let error = block_on(run_mode_entry(
        store(),
        "app".into(),
        None,
        "shooting/stills".into(),
        Arc::new(WholeStepDeadlineTransport {
            deadline_ms: 60_000,
            pending_read_dropped: dropped.clone(),
        }),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("whole-step clock wins over a fresh per-call backstop");

    assert!(matches!(
        error,
        PtpExecutorError::StepFailed {
            kind: camera_protocol_ffi::ExecutorStepFailureKind::DeadlineExceeded,
            ref detail,
            ..
        } if detail.contains("step deadline")
    ));
    assert!(dropped.load(Ordering::SeqCst));
}

// --- Action failure conditions (MANIFEST_SCHEMA §11.33, #352) ---------------
//
// The GFX100 II `enumerateObjects` and `importObjects` actions declare that a
// final 0x9050 failure answering 0x2019 is `mediaSlotUnavailable` for slot 1.
// Both run the same prime retry. The simulator produces that failure through
// its `memoryCardSlot1Empty` state.

const EMPTY_SLOT_STATE: &str = "memoryCardSlot1Empty";

impl EngineTransport {
    fn enter_state(&self, name: &str) {
        let overlay = camera_sim::StateOverlay {
            states: BTreeMap::from([(name.to_string(), true)]),
            ..Default::default()
        };
        self.state
            .lock()
            .expect("state")
            .engine
            .apply_state_overlay(&overlay)
            .expect("declared simulator state");
    }
}

/// The shipped GFX100 II manifest with one activity spanning the whole
/// `enumerateObjects` initiator, so activity telemetry can be compared with
/// the returned error.
fn store_with_enumeration_activity() -> Arc<ConfigStore> {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let anchor = "      enumerateObjects:\n        mode: image-transfer\n        initiator:\n";
    let body = original.replacen(
        anchor,
        &format!(
            "{anchor}          activities:
            - id: camera.test.enumerate
              version: 1
              displayRole: preparingConnection
              defaultExpectedDurationMs: 10
              interactionRequired: false
              executorSpan: {{ sequence: steps, startStep: 0, endStepExclusive: 3 }}
"
        ),
        1,
    );
    assert_ne!(body, original, "enumerateObjects anchor missing");
    store_from_body(body)
}

fn image_transfer_transport(store: &Arc<ConfigStore>) -> Arc<EngineTransport> {
    let transport = Arc::new(EngineTransport::new(
        "app",
        PtpFraming::Compressed,
        PtpFraming::Usb,
    ));
    block_on(run_mode_entry(
        store.clone(),
        "app".into(),
        None,
        "image-transfer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("image-transfer entry succeeds");
    transport
}

fn enumerate(
    store: Arc<ConfigStore>,
    transport: Arc<EngineTransport>,
    activities: Arc<Activities>,
) -> Result<PtpExecutionOutcome, PtpExecutorError> {
    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        activities,
        Vec::new(),
    ))
}

fn import_objects(
    store: Arc<ConfigStore>,
    transport: Arc<EngineTransport>,
) -> Result<PtpExecutionOutcome, PtpExecutorError> {
    block_on(run_initiator_action(
        store,
        "app".into(),
        ActionVerb::ImportObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
}

fn context_keys(context: &[camera_protocol_ffi::KeyValue]) -> Vec<&str> {
    context.iter().map(|entry| entry.key.as_str()).collect()
}

fn context_value<'a>(context: &'a [camera_protocol_ffi::KeyValue], key: &str) -> &'a str {
    context
        .iter()
        .find(|entry| entry.key == key)
        .unwrap_or_else(|| panic!("context has {key}: {context:?}"))
        .value
        .as_str()
}

/// Step path of the prime retry's 0x9050 in `enumerateObjects`.
const ENUMERATE_PRIME_STEP: &str = "steps[0].retry.steps[0].sendOp";
/// Step path of the same 0x9050 in `importObjects`, after its nine arm steps.
const IMPORT_PRIME_STEP: &str = "steps[9].retry.steps[0].sendOp";

/// Assert `error` is the classified empty-slot import failure at `expected_step`.
fn assert_empty_slot_condition_at(error: &PtpExecutorError, expected_step: &str) {
    let PtpExecutorError::StepFailed {
        step,
        kind,
        detail,
        context,
    } = error
    else {
        panic!("expected StepFailed, got {error:?}");
    };
    assert_eq!(*kind, ExecutorStepFailureKind::ConditionRejected);
    assert_eq!(step, expected_step);
    assert_eq!(detail, "operation 0x9050 returned 0x2019");
    assert_eq!(
        context_keys(context),
        [
            "operation",
            "response",
            "transactionId",
            "condition",
            "slot"
        ]
    );
    assert_eq!(context_value(context, "operation"), "0x9050");
    assert_eq!(context_value(context, "response"), "0x2019");
    assert!(context_value(context, "transactionId")
        .parse::<u32>()
        .is_ok());
    assert_eq!(context_value(context, "condition"), "mediaSlotUnavailable");
    assert_eq!(context_value(context, "slot"), "1");
}

/// Assert `error` is the classified empty-slot failure from `enumerateObjects`.
fn assert_empty_slot_condition(error: &PtpExecutorError) {
    assert_empty_slot_condition_at(error, ENUMERATE_PRIME_STEP);
}

#[test]
fn empty_slot_import_failure_reports_the_declared_condition() {
    let store = store();
    let transport = image_transfer_transport(&store);
    transport.enter_state(EMPTY_SLOT_STATE);

    let error = enumerate(store, transport.clone(), Arc::new(Activities::default()))
        .expect_err("every import attempt is refused");

    assert_empty_slot_condition(&error);
    // The rule does not shorten the retry: all five attempts run first.
    assert_eq!(transport.request_count(0x9050, &[]), 5);
    assert_eq!(transport.request_count(0x1015, &[0xd620]), 0);
}

#[test]
fn enumeration_succeeds_without_the_empty_slot_state() {
    let store = store();
    let transport = image_transfer_transport(&store);
    let outcome = enumerate(store, transport.clone(), Arc::new(Activities::default()))
        .expect("enumeration succeeds with a card in slot 1");
    assert!(outcome
        .collections
        .iter()
        .any(|collection| collection.key == "objectHandles"));
    assert_eq!(transport.request_count(0x9050, &[]), 1);
}

#[test]
fn transient_import_refusal_recovers_without_classification() {
    let store = store();
    let transport = image_transfer_transport(&store);
    transport.install_fault(fault(
        0x9050,
        None,
        Some(2),
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    enumerate(store, transport.clone(), Arc::new(Activities::default()))
        .expect("a brief 0x2019 is retried away");
    assert_eq!(transport.request_count(0x9050, &[]), 3);
}

#[test]
fn empty_slot_import_objects_reports_the_declared_condition() {
    let store = store();
    let transport = image_transfer_transport(&store);
    transport.enter_state(EMPTY_SLOT_STATE);

    let error =
        import_objects(store, transport.clone()).expect_err("every import attempt is refused");

    assert_empty_slot_condition_at(&error, IMPORT_PRIME_STEP);
    // The rule does not shorten the retry: all five attempts run first.
    assert_eq!(transport.request_count(0x9050, &[]), 5);
    assert_eq!(transport.request_count(0x1015, &[0xd620]), 0);
}

#[test]
fn import_objects_succeeds_without_the_empty_slot_state() {
    let store = store();
    let transport = image_transfer_transport(&store);
    import_objects(store, transport.clone()).expect("import succeeds with a card in slot 1");
    assert_eq!(transport.request_count(0x9050, &[]), 1);
    assert_eq!(transport.request_count(0x1015, &[0xd620]), 1);
}

/// Run enumeration with a persistent fault and return the escaping error.
fn enumerate_with_fault(
    operation: u16,
    params: Option<Vec<u32>>,
    response: u16,
) -> PtpExecutorError {
    let store = store();
    let transport = image_transfer_transport(&store);
    transport.install_fault(fault(
        operation,
        params,
        None,
        FaultMutation::FailResponse { response },
    ));
    enumerate(store, transport, Arc::new(Activities::default()))
        .expect_err("persistent fault fails the action")
}

fn assert_unclassified(error: &PtpExecutorError, operation: &str, response: &str) {
    let PtpExecutorError::StepFailed { kind, context, .. } = error else {
        panic!("expected StepFailed, got {error:?}");
    };
    assert_eq!(*kind, ExecutorStepFailureKind::Other);
    assert_eq!(
        context_keys(context),
        ["operation", "response", "transactionId"]
    );
    assert_eq!(context_value(context, "operation"), operation);
    assert_eq!(context_value(context, "response"), response);
}

#[test]
fn undeclared_final_failures_stay_unclassified() {
    // Same response, different operation: a later count read.
    let error = enumerate_with_fault(0x1015, Some(vec![0xd620]), 0x2019);
    assert_unclassified(&error, "0x1015", "0x2019");

    // Same operation, a retry-selected response the rule does not list.
    let error = enumerate_with_fault(0x9050, None, 0x2013);
    assert_unclassified(&error, "0x9050", "0x2013");

    // Same operation, a response the retry does not select.
    let error = enumerate_with_fault(0x9050, None, 0x2005);
    assert_unclassified(&error, "0x9050", "0x2005");
}

#[test]
fn sink_entry_point_reports_the_same_condition() {
    let store = store();
    let transport = image_transfer_transport(&store);
    transport.enter_state(EMPTY_SLOT_STATE);
    let error = block_on(run_initiator_action_to_sink(
        store,
        "app".into(),
        ActionVerb::EnumerateObjects,
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Arc::new(RecordingSink::default()),
        Vec::new(),
    ))
    .expect_err("every import attempt is refused");
    assert_empty_slot_condition(&error);
}

#[test]
fn activity_failure_agrees_with_the_classified_error() {
    let store = store_with_enumeration_activity();
    let transport = image_transfer_transport(&store);
    transport.enter_state(EMPTY_SLOT_STATE);
    let activities = Arc::new(Activities::default());

    let error = enumerate(store, transport, activities.clone())
        .expect_err("every import attempt is refused");
    assert_empty_slot_condition(&error);

    let events = activities.0.lock().expect("activities");
    let retries: Vec<&ConnectionActivityRetry> = events
        .iter()
        .filter_map(|event| match event {
            ConnectionActivityEvent::Retrying { retry, .. } => Some(retry),
            _ => None,
        })
        .collect();
    // Replayed attempts do not end the action, so they stay unclassified.
    assert_eq!(retries.len(), 4);
    for retry in &retries {
        assert_eq!(
            retry.failure,
            ConnectionActivityFailure {
                kind: ExecutorStepFailureKind::Other,
                context: Vec::new(),
            }
        );
    }
    let failure = events
        .iter()
        .find_map(|event| match event {
            ConnectionActivityEvent::Failed { id, failure, .. }
                if id == "camera.test.enumerate" =>
            {
                Some(failure)
            }
            _ => None,
        })
        .expect("the enumeration activity fails");
    assert_eq!(failure.kind, ExecutorStepFailureKind::ConditionRejected);
    assert_eq!(context_keys(&failure.context), ["condition", "slot"]);
    assert_eq!(
        context_value(&failure.context, "condition"),
        "mediaSlotUnavailable"
    );
    assert_eq!(context_value(&failure.context, "slot"), "1");
}

#[test]
fn unclassified_activity_failure_keeps_kind_other() {
    let store = store_with_enumeration_activity();
    let transport = image_transfer_transport(&store);
    transport.install_fault(fault(
        0x9050,
        None,
        None,
        FaultMutation::FailResponse { response: 0x2005 },
    ));
    let activities = Arc::new(Activities::default());
    let error = enumerate(store, transport, activities.clone()).expect_err("refused");
    assert_unclassified(&error, "0x9050", "0x2005");
    let events = activities.0.lock().expect("activities");
    assert!(events.iter().any(|event| matches!(
        event,
        ConnectionActivityEvent::Failed { failure, .. }
            if failure.kind == ExecutorStepFailureKind::Other && failure.context.is_empty()
    )));
}

/// The GFX100 II manifest extended so `importObjects` declares failure
/// conditions across both projected preparation steps (with a leading step that
/// shifts `object_info_step_index` to 1) and unprojected steps (the preamble
/// `0x9050`, a preamble `sendOp: "0x1015"`, and the chunk-loop `0x101b`).
fn store_with_selected_object_preparation_conditions() -> Arc<ConfigStore> {
    let original = data("fuji/gfx100ii/gfx100ii.yaml");
    let preamble_anchor =
        "            - { sendOp: \"0x9054\", params: [0x10000001], tolerant: true }\n";
    let body = original.replacen(
        preamble_anchor,
        &format!(
            "{preamble_anchor}            - {{ sendOp: \"0x1015\", params: [0xd212], tolerant: true }}\n"
        ),
        1,
    );
    assert_ne!(body, original, "importObjects preamble anchor missing");

    let prep_anchor = "                  body:\n                    - sendOp: \"0x1008\"\n";
    let with_shifted_prep = body.replacen(
        prep_anchor,
        "                  body:\n                    - { getProp: \"0xd212\", tolerant: true }\n                    - sendOp: \"0x1008\"\n",
        1,
    );
    assert_ne!(
        with_shifted_prep, body,
        "importObjects forEach body anchor missing"
    );

    let rules_anchor = "          failureConditions:\n            - operation: \"0x9050\"\n              whenResponseCodes: [\"0x2019\"]\n              condition: mediaSlotUnavailable\n              context: { slot: \"1\" }\n              evidence: [fieldImageImportSlot1Empty20260718]\n        triggers: []\n";
    let with_rules = with_shifted_prep.replacen(
        rules_anchor,
        r#"          failureConditions:
            - operation: "0x9050"
              whenResponseCodes: ["0x2019"]
              condition: mediaSlotUnavailable
              context: { slot: "1" }
              evidence: [fieldImageImportSlot1Empty20260718]
            - operation: "0x1015"
              whenResponseCodes: ["0x2019"]
              condition: mediaSlotUnavailable
              context: { slot: "4" }
              evidence: [fieldImageImportSlot1Empty20260718]
            - operation: "0x1008"
              whenResponseCodes: ["0x2019"]
              condition: mediaSlotUnavailable
              context: { slot: "1" }
              evidence: [fieldImageImportSlot1Empty20260718]
            - operation: "0x9803"
              whenResponseCodes: ["0x2019"]
              condition: mediaSlotUnavailable
              context: { slot: "2" }
              evidence: [fieldImageImportSlot1Empty20260718]
            - operation: "0x101b"
              whenResponseCodes: ["0x2019"]
              condition: mediaSlotUnavailable
              context: { slot: "3" }
              evidence: [fieldImageImportSlot1Empty20260718]
        triggers: []
"#,
        1,
    );
    assert_ne!(
        with_rules, with_shifted_prep,
        "importObjects failureConditions anchor missing"
    );
    store_from_body(with_rules)
}

fn run_selected_object_prep(
    store: Arc<ConfigStore>,
    transport: Arc<EngineTransport>,
    handle_slot: String,
    handle: u32,
) -> Result<PtpExecutionOutcome, PtpExecutorError> {
    block_on(run_selected_object_preparation(
        store,
        "app".into(),
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        vec![PtpRuntimeValue {
            key: handle_slot,
            value: handle as u64,
        }],
    ))
}

fn assert_classified_condition(
    error: &PtpExecutorError,
    expected_step: &str,
    expected_operation: &str,
    expected_response: &str,
    expected_slot: &str,
) {
    let PtpExecutorError::StepFailed {
        step,
        kind,
        detail,
        context,
    } = error
    else {
        panic!("expected StepFailed, got {error:?}");
    };
    assert_eq!(*kind, ExecutorStepFailureKind::ConditionRejected);
    assert_eq!(step, expected_step);
    assert_eq!(
        detail,
        &format!("operation {expected_operation} returned {expected_response}")
    );
    assert_eq!(
        context_keys(context),
        [
            "operation",
            "response",
            "transactionId",
            "condition",
            "slot"
        ]
    );
    assert_eq!(context_value(context, "operation"), expected_operation);
    assert_eq!(context_value(context, "response"), expected_response);
    assert!(context_value(context, "transactionId")
        .parse::<u32>()
        .is_ok());
    assert_eq!(context_value(context, "condition"), "mediaSlotUnavailable");
    assert_eq!(context_value(context, "slot"), expected_slot);
}

#[test]
fn selected_object_preparation_classifies_declared_projected_conditions() {
    let store = store_with_selected_object_preparation_conditions();
    let projection = store
        .selected_object_transfer("app".into())
        .expect("projection query")
        .expect("app projection");
    assert_eq!(projection.object_info_step_index, 1);
    let handle_slot = projection.params[0].clone();

    // Direct projected step (0x1008) remapped to steps[1].sendOp.
    let transport = image_transfer_transport(&store);
    let handle = transport.first_handle();
    transport.install_fault(fault(
        0x1008,
        Some(vec![handle]),
        None,
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let error = run_selected_object_prep(store.clone(), transport, handle_slot.clone(), handle)
        .expect_err("projected 0x1008 refusal ends preparation");
    assert_classified_condition(&error, "steps[1].sendOp", "0x1008", "0x2019", "1");

    // Nested projected step (0x9803 inside if.then) remapped to steps[2].if.then[0].sendOp.
    let transport = image_transfer_transport(&store);
    let handle = transport.first_handle();
    let mut sentinel_object_info = ptp_core::Writer::new();
    ptp_core::ObjectInfo {
        storage_id: 0x0001_0001,
        object_format: ptp_core::codes::format::EXIF_JPEG,
        object_compressed_size: u32::MAX,
        filename: "DSCF0001.MOV".into(),
        ..Default::default()
    }
    .encode(&mut sentinel_object_info)
    .expect("encode sentinel ObjectInfo");
    transport.override_next_data(0x1008, vec![handle], sentinel_object_info.into_vec());
    transport.install_fault(fault(
        0x9803,
        Some(vec![handle, 0xdc04]),
        None,
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let error = run_selected_object_prep(store, transport, handle_slot, handle)
        .expect_err("projected nested 0x9803 refusal ends preparation");
    assert_classified_condition(
        &error,
        "steps[2].if.then[0].sendOp",
        "0x9803",
        "0x2019",
        "2",
    );
}

#[test]
fn selected_object_preparation_leaves_unclassified_and_unprojected_failures_other() {
    let custom_store = store_with_selected_object_preparation_conditions();
    let projection = custom_store
        .selected_object_transfer("app".into())
        .expect("projection query")
        .expect("app projection");
    let handle_slot = projection.params[0].clone();

    // Unclassified response code on a projected step with a declared rule.
    let transport = image_transfer_transport(&custom_store);
    let handle = transport.first_handle();
    transport.install_fault(fault(
        0x1008,
        Some(vec![handle]),
        None,
        FaultMutation::FailResponse { response: 0x2005 },
    ));
    let error =
        run_selected_object_prep(custom_store.clone(), transport, handle_slot.clone(), handle)
            .expect_err("unclassified 0x1008 response fails preparation");
    assert_unclassified(&error, "0x1008", "0x2005");

    // Rule bound only to an unprojected preamble `sendOp: "0x1015"` must not
    // classify the projected `getProp: "0xd235"` step's wire 0x1015 failure.
    let transport = image_transfer_transport(&custom_store);
    let handle = transport.first_handle();
    transport.install_fault(fault(
        0x1015,
        Some(vec![0xd235]),
        None,
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let error = run_selected_object_prep(custom_store, transport, handle_slot, handle)
        .expect_err("unprojected 0x1015 condition stays out of preparation");
    assert_unclassified(&error, "0x1015", "0x2019");

    // Shipped manifest: importObjects declares only an unprojected 0x9050 rule.
    let shipped = store();
    let shipped_projection = shipped
        .selected_object_transfer("app".into())
        .expect("shipped projection")
        .expect("shipped app projection");
    let transport = image_transfer_transport(&shipped);
    let handle = transport.first_handle();
    transport.install_fault(fault(
        0x1008,
        Some(vec![handle]),
        None,
        FaultMutation::FailResponse { response: 0x2019 },
    ));
    let error = run_selected_object_prep(
        shipped,
        transport,
        shipped_projection.params[0].clone(),
        handle,
    )
    .expect_err("unclassified 0x1008 fails on shipped manifest");
    assert_unclassified(&error, "0x1008", "0x2019");
}

impl EngineTransport {
    fn from_manifest_yaml(
        yaml: &str,
        connection: &str,
        framing: PtpFraming,
        event_framing: PtpFraming,
    ) -> Self {
        let manifest = CameraManifest::from_yaml(yaml).expect("manifest loads");
        let root = unique_temp_root("ptpsim-ffi-custom");
        let dcim = root.join("DCIM/100_FUJI");
        std::fs::create_dir_all(&dcim).expect("temp media root");
        std::fs::write(dcim.join("DSCF0001.JPG"), b"\xff\xd8ffi-test\xff\xd9").expect("test jpeg");
        let mut media = MediaStore::open(root).expect("media store");
        media.scan().expect("scan media");
        let first_handle = media
            .handles(ObjectQuery {
                format: Some(ptp_core::codes::format::EXIF_JPEG),
                ..Default::default()
            })
            .into_iter()
            .next()
            .expect("jpeg handle");
        let mut engine = Engine::new(manifest, media);
        engine.bind_connection(connection);
        let reply = engine.on_operation(
            &OperationRequest {
                data_phase_info: 1,
                code: ptp_core::codes::op::OPEN_SESSION,
                transaction_id: 1,
                params: vec![1],
            },
            None,
        );
        assert!(matches!(reply, Reply::Response(response) if response.code == 0x2001));
        Self {
            framing,
            event_framing,
            state: Mutex::new(EngineState {
                engine,
                pending_data_out: None,
                replies: VecDeque::new(),
                operations: Vec::new(),
                requests: Vec::new(),
                data_writes: Vec::new(),
                opened_channels: Vec::new(),
                calls: Vec::new(),
                operations_by_tid: BTreeMap::new(),
                next_tid: 2,
            }),
            first_handle,
            suppress_events: AtomicBool::new(false),
            fire_deadlines: AtomicBool::new(false),
            truncate_standard_data: AtomicBool::new(false),
            standard_data_total_override: Mutex::new(None),
            duplicate_single_frame_data: AtomicBool::new(false),
            data_override: Mutex::new(VecDeque::new()),
            close_calls: AtomicUsize::new(0),
            reopen_calls: AtomicUsize::new(0),
        }
    }

    fn set_prop_u16(&self, prop: u16, value: u16) {
        let mut state = self.state.lock().expect("state");
        let tid = state.next_tid;
        state.next_tid += 1;
        let reply = state.engine.on_operation(
            &OperationRequest {
                data_phase_info: 2,
                code: ptp_core::codes::op::SET_DEVICE_PROP_VALUE,
                transaction_id: tid,
                params: vec![u32::from(prop)],
            },
            Some(&value.to_le_bytes()),
        );
        assert!(matches!(reply, Reply::Response(response) if response.code == 0x2001));
    }
}

#[test]
fn xa7_legacy_app_entries_extract_df00_from_d212_and_select_expected_branch() {
    let xa7_yaml = data("fuji/xa7/xa7.yaml");
    let store = ConfigStore::from_bundle(xa7_yaml.clone(), Some(data("fuji/fuji.yaml")))
        .expect("X-A7 bundle loads");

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
        let transport = Arc::new(EngineTransport::from_manifest_yaml(
            &xa7_yaml,
            "legacy-app",
            PtpFraming::Usb,
            PtpFraming::Usb,
        ));
        if df00_value != 4 {
            transport.set_prop_u16(0xdf00, df00_value);
        }
        let outcome = block_on(run_mode_entry(
            store.clone(),
            "legacy-app".into(),
            None,
            mode.into(),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ))
        .unwrap_or_else(|error| panic!("{mode} with 0xdf00={df00_value} failed: {error}"));

        assert_eq!(transport.request_count(0x1015, &[0xd212]), 1, "{mode}");
        assert_eq!(
            transport.request_count(0x1015, &[0xdf00]),
            0,
            "{mode} must not direct-read 0xdf00"
        );
        assert_eq!(
            transport.data_writes(0x1016, &[0xdf01]),
            [expected_df01.to_le_bytes().to_vec()],
            "{mode} with 0xdf00={df00_value}"
        );
        assert!(outcome.scope.iter().any(|entry| {
            entry.key == "cameraFunctionMode"
                && matches!(entry.value, ActionValue::U64 { value } if value == u64::from(df00_value))
        }));
    }
}

#[test]
fn record_member_capture_rejects_missing_member_without_reusing_stale_observed_state() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: RecordMember, firmware: "1" }
operations:
  "0x1002": { name: OpenSession, connections: [legacy-app] }
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
properties:
  "0xdf00": { name: cameraFunctionMode, type: u16, access: readWrite, initialValue: 6 }
  "0xd220": { name: receiverAvailability, type: u32, access: readOnly, initialValue: 68 }
  "0xd212":
    name: liveStatus
    type: u8a
    access: readOnly
    payload:
      form: recordStream
      countWidth: 2
      record: { codeWidth: 2, valueWidth: 4 }
      members:
        - { code: "0xdf00", encoding: { kind: fixed, width: 4 } }
        - "0xd220"
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - { getProp: "0xd212" }
          - getProp: "0xd212"
            captures: [{ bind: cameraFunctionMode, as: recordMember, member: "0xdf00" }]
modes:
  viewer: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");
    let transport = Arc::new(EngineTransport::from_manifest_yaml(
        yaml,
        "legacy-app",
        PtpFraming::Usb,
        PtpFraming::Usb,
    ));
    // First 0xd212 read succeeds normally and populates self.observed with 0xdf00=6.
    // Second 0xd212 read omits 0xdf00 (only 0xd220=0x44); recordMember must fail rather
    // than reading stale 0xdf00=6 back from self.observed.
    transport.install_fault(FaultSpec {
        selector: FaultSelector {
            operation: 0x1015,
            params: Some(vec![0xd212]),
            skip: 1,
            count: Some(1),
        },
        mutation: FaultMutation::ReplaceData {
            bytes: vec![
                0x01, 0x00, // count = 1
                0x20, 0xd2, 0x44, 0x00, 0x00, 0x00, // 0xd220 = 0x44
            ],
        },
    });

    let error = block_on(run_mode_entry(
        store,
        "legacy-app".into(),
        None,
        "viewer".into(),
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("omitted recordMember must fail instead of reusing stale observed value");

    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::Other,
                ref detail,
                ..
            } if detail.contains("omitted member 0xdf00")
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn record_member_capture_rejects_negative_signed_member() {
    let yaml = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: NegativeMember, firmware: "1" }
operations:
  "0x1002": { name: OpenSession, connections: [legacy-app] }
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
properties:
  "0x5010": { name: exposureBias, type: i16, access: readWrite, initialValue: -5 }
  "0xd212":
    name: liveStatus
    type: u8a
    access: readOnly
    payload:
      form: recordStream
      countWidth: 2
      record: { codeWidth: 2, valueWidth: 4 }
      members:
        - { code: "0x5010", encoding: { kind: signed, width: 4 } }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - getProp: "0xd212"
            captures: [{ bind: bias, as: recordMember, member: "0x5010" }]
modes:
  viewer: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");
    let transport = Arc::new(EngineTransport::from_manifest_yaml(
        yaml,
        "legacy-app",
        PtpFraming::Usb,
        PtpFraming::Usb,
    ));

    let error = block_on(run_mode_entry(
        store,
        "legacy-app".into(),
        None,
        "viewer".into(),
        transport,
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect_err("negative signed recordMember value must fail decode");

    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::Other,
                ref detail,
                ..
            } if detail.contains("non-numeric or negative")
        ),
        "unexpected error: {error:?}"
    );
}

#[derive(Default)]
struct VirtualClockState {
    now_ms: u64,
    next_id: u64,
    timers: Vec<(u64, u64)>,
    sleep_requests: Vec<u32>,
}

struct VirtualClockTimer {
    clock: Arc<Mutex<VirtualClockState>>,
    id: u64,
    deadline_ms: u64,
}

impl VirtualClockTimer {
    fn schedule(clock: Arc<Mutex<VirtualClockState>>, delay_ms: u64, record_sleep: bool) -> Self {
        let mut state = clock.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        if record_sleep {
            state.sleep_requests.push(delay_ms as u32);
        }
        let deadline_ms = state.now_ms.saturating_add(delay_ms);
        state.timers.push((id, deadline_ms));
        drop(state);
        Self {
            clock,
            id,
            deadline_ms,
        }
    }
}

impl Future for VirtualClockTimer {
    type Output = ();

    fn poll(self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.clock.lock().unwrap();
        if state.now_ms >= self.deadline_ms {
            state.timers.retain(|(id, _)| *id != self.id);
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for VirtualClockTimer {
    fn drop(&mut self) {
        let mut state = self.clock.lock().unwrap();
        state.timers.retain(|(id, _)| *id != self.id);
    }
}

fn drive_virtual_clock<F: Future>(clock: &Arc<Mutex<VirtualClockState>>, fut: F) -> F::Output {
    let mut fut = Box::pin(fut);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
        let mut state = clock.lock().unwrap();
        let next = state
            .timers
            .iter()
            .map(|(_, deadline)| *deadline)
            .min()
            .expect("virtual clock stalled with no pending timer or reply");
        state.now_ms = state.now_ms.max(next);
    }
}

struct DelayedReplyFrameTransport {
    clock: Arc<Mutex<VirtualClockState>>,
    reply_delay_ms: Option<u64>,
    next_txn: AtomicUsize,
    last_txn: AtomicUsize,
}

impl DelayedReplyFrameTransport {
    fn new(clock: Arc<Mutex<VirtualClockState>>, reply_delay_ms: Option<u64>) -> Self {
        Self {
            clock,
            reply_delay_ms,
            next_txn: AtomicUsize::new(1),
            last_txn: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for DelayedReplyFrameTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }

    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        let txn = self.next_txn.fetch_add(1, Ordering::SeqCst);
        self.last_txn.store(txn, Ordering::SeqCst);
        Ok(txn as u32)
    }

    async fn send_command_frame(&self, _frame: Vec<u8>) -> Result<(), PtpTransportError> {
        Ok(())
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        match self.reply_delay_ms {
            Some(delay_ms) => {
                VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                let txn = self.last_txn.load(Ordering::SeqCst) as u32;
                let packet = PtpIpPacket::OperationResponse(ptp_core::OperationResponse {
                    code: ptp_core::codes::resp::OK,
                    transaction_id: txn,
                    params: Vec::new(),
                });
                Ok(protocol_primitives::usb_ptp::encode(&packet).expect("encode OK"))
            }
            None => futures::future::pending().await,
        }
    }

    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        unreachable!()
    }

    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        unreachable!()
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        unreachable!()
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        VirtualClockTimer::schedule(Arc::clone(&self.clock), u64::from(ms), true).await;
        Ok(())
    }
}

#[test]
fn step_timeout_override_waits_past_default_10s_and_fails_at_30s_when_silent() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: DeferredMode }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
operations:
  "0x1016": { name: SetDevicePropValue, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
modes:
  viewer: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // Reply at 15,000 ms (past the 10,000 ms default) succeeds under timeoutMs: 30000.
    let clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let transport = Arc::new(DelayedReplyFrameTransport::new(
        Arc::clone(&clock),
        Some(15_000),
    ));
    let outcome = drive_virtual_clock(
        &clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "viewer".into(),
            transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("30s step timeout waits past 10s for reply at 15s");
    assert_eq!(outcome.steps_run, 1);
    let state = clock.lock().unwrap();
    assert_eq!(state.now_ms, 15_000);
    assert!(
        state.sleep_requests.iter().all(|&ms| ms == 30_000),
        "expected only 30,000 ms deadlines, got {:?}",
        state.sleep_requests
    );
    drop(state);

    // Silent peer fails with DeadlineExceeded at exactly 30,000 ms.
    let silent_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let silent_transport = Arc::new(DelayedReplyFrameTransport::new(
        Arc::clone(&silent_clock),
        None,
    ));
    let error = drive_virtual_clock(
        &silent_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "viewer".into(),
            silent_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("silent peer must time out at 30,000 ms");
    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("30000ms")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(silent_clock.lock().unwrap().now_ms, 30_000);
}

#[test]
fn nested_if_step_timeout_above_60s_is_not_clipped_by_default_step_deadline() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: LongNestedStep }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
operations:
  "0x1016": { name: SetDevicePropValue, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - if:
              slot: mode
              equals: 6
              then:
                - { setProp: "0xdf01", value: 9, timeoutMs: 90000 }
modes:
  viewer: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // Reply at 75,000 ms succeeds without being clipped by DEFAULT_STEP_TIMEOUT_MS (60,000 ms).
    let clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let transport = Arc::new(DelayedReplyFrameTransport::new(
        Arc::clone(&clock),
        Some(75_000),
    ));
    let outcome = drive_virtual_clock(
        &clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "viewer".into(),
            transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 6,
            }],
        ),
    )
    .expect("nested 90s step inside if must not be clipped at 60s");
    assert_eq!(outcome.steps_run, 2);
    assert_eq!(clock.lock().unwrap().now_ms, 75_000);

    // Silent peer times out at 90,000 ms, not 60,000 ms.
    let silent_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let silent_transport = Arc::new(DelayedReplyFrameTransport::new(
        Arc::clone(&silent_clock),
        None,
    ));
    let error = drive_virtual_clock(
        &silent_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "viewer".into(),
            silent_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 6,
            }],
        ),
    )
    .expect_err("silent peer must time out at 90,000 ms");
    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("90000ms")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(silent_clock.lock().unwrap().now_ms, 90_000);
}

#[derive(Default)]
struct RecordingTxnTransport {
    calls: Mutex<Vec<(u16, Vec<u32>, u32)>>,
}

#[async_trait::async_trait]
impl PtpTransactionTransport for RecordingTxnTransport {
    async fn execute(
        &self,
        opcode: u16,
        params: Vec<u32>,
        _data_out: Option<Vec<u8>>,
        timeout_ms: u32,
    ) -> Result<PtpTransactionResult, PtpTransactionError> {
        self.calls
            .lock()
            .unwrap()
            .push((opcode, params, timeout_ms));
        Ok(PtpTransactionResult {
            response_code: ptp_core::codes::resp::OK,
            params: Vec::new(),
            data_in: None,
        })
    }

    async fn read_partial_object(
        &self,
        _handle: u32,
        _offset: u64,
        _length: u32,
        _timeout_ms: u32,
    ) -> Result<Vec<u8>, PtpTransactionError> {
        unreachable!()
    }

    async fn next_event(
        &self,
        _event_code: u16,
    ) -> Result<PtpTransactionEvent, PtpTransactionError> {
        unreachable!()
    }

    async fn shutdown(&self) -> Result<(), PtpTransactionError> {
        Ok(())
    }

    async fn sleep(&self, _ms: u32) -> Result<(), PtpTransactionError> {
        futures::future::pending().await
    }
}

#[test]
fn transaction_seam_forwards_step_timeout_ms_to_execute() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: TxnTimeout }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
  "0xdf22": { name: photoViewerVersion, type: u32, access: readWrite, initialValue: 5 }
operations:
  "0x1016": { name: SetDevicePropValue, connections: [daemon-link] }
connections:
  daemon-link:
    kind: usb
    session: { ownership: daemonAttached }
    modes: [viewer]
    entries:
      - to: viewer
        steps:
          - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
          - { setProp: "0xdf22", value: 5 }
modes:
  viewer: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");
    let transport = Arc::new(RecordingTxnTransport::default());
    let outcome = block_on(run_mode_entry_txn(
        store,
        "daemon-link".into(),
        None,
        "viewer".into(),
        transport.clone(),
        Arc::new(Reports::default()),
        Arc::new(Activities::default()),
        Vec::new(),
    ))
    .expect("transaction mode entry succeeds");

    assert_eq!(outcome.steps_run, 2);
    assert_eq!(
        *transport.calls.lock().unwrap(),
        vec![
            (0x1016, vec![0xdf01], 30_000),
            (0x1016, vec![0xdf22], 10_000),
        ]
    );
}

enum ScriptedFrameReply {
    Ok {
        delay_ms: u64,
        payload: Option<Vec<u8>>,
    },
    Response {
        delay_ms: u64,
        code: u16,
    },
    Hang,
}

struct ScriptedClockFrameTransport {
    clock: Arc<Mutex<VirtualClockState>>,
    replies: Mutex<VecDeque<ScriptedFrameReply>>,
    pending_frames: Mutex<VecDeque<Vec<u8>>>,
    next_txn: AtomicUsize,
    last_txn: AtomicUsize,
    last_op: AtomicUsize,
}

impl ScriptedClockFrameTransport {
    fn new(clock: Arc<Mutex<VirtualClockState>>, replies: Vec<ScriptedFrameReply>) -> Self {
        Self {
            clock,
            replies: Mutex::new(replies.into()),
            pending_frames: Mutex::new(VecDeque::new()),
            next_txn: AtomicUsize::new(1),
            last_txn: AtomicUsize::new(0),
            last_op: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for ScriptedClockFrameTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }

    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        let txn = self.next_txn.fetch_add(1, Ordering::SeqCst);
        self.last_txn.store(txn, Ordering::SeqCst);
        Ok(txn as u32)
    }

    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        if let Ok(PtpIpPacket::OperationRequest(req)) = protocol_primitives::usb_ptp::decode(&frame)
        {
            self.last_op.store(req.code as usize, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        if let Some(frame) = self.pending_frames.lock().unwrap().pop_front() {
            return Ok(frame);
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedFrameReply::Hang);
        let txn = self.last_txn.load(Ordering::SeqCst) as u32;
        let op = self.last_op.load(Ordering::SeqCst) as u16;
        match reply {
            ScriptedFrameReply::Ok { delay_ms, payload } => {
                if delay_ms > 0 {
                    VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                }
                let ok_frame = protocol_primitives::usb_ptp::encode(
                    &PtpIpPacket::OperationResponse(ptp_core::OperationResponse {
                        code: ptp_core::codes::resp::OK,
                        transaction_id: txn,
                        params: Vec::new(),
                    }),
                )
                .expect("encode OK");
                if let Some(bytes) = payload {
                    let data_frame = protocol_primitives::usb_ptp::encode_data(op, txn, &bytes);
                    self.pending_frames.lock().unwrap().push_back(ok_frame);
                    Ok(data_frame)
                } else {
                    Ok(ok_frame)
                }
            }
            ScriptedFrameReply::Response { delay_ms, code } => {
                if delay_ms > 0 {
                    VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                }
                let frame = protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationResponse(
                    ptp_core::OperationResponse {
                        code,
                        transaction_id: txn,
                        params: Vec::new(),
                    },
                ))
                .expect("encode response");
                Ok(frame)
            }
            ScriptedFrameReply::Hang => futures::future::pending().await,
        }
    }

    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        unreachable!()
    }

    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        unreachable!()
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        unreachable!()
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        VirtualClockTimer::schedule(Arc::clone(&self.clock), u64::from(ms), true).await;
        Ok(())
    }
}

#[test]
fn read_echo_and_repeated_send_op_scale_leaf_step_deadline() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: MultiOpLeaf }
properties:
  "0xdf2a": { name: echoProp, type: u16, access: readWrite, initialValue: 7 }
operations:
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
  "0x1016": { name: SetDevicePropValue, connections: [legacy-app] }
  "0x902b": { name: RepeatOp, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [echo-mode, repeat-mode]
    entries:
      - to: echo-mode
        steps:
          - { readEcho: "0xdf2a", timeoutMs: 30000 }
      - to: repeat-mode
        steps:
          - { sendOp: "0x902b", repeat: 4, timeoutMs: 20000 }
modes:
  echo-mode: {}
  repeat-mode: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // ReadEcho with timeoutMs: 30000: 20 s read + 20 s write = 40 s succeeds (leaf cap 60 s).
    let echo_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let echo_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&echo_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 20_000,
                payload: Some(7u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 20_000,
                payload: None,
            },
        ],
    ));
    let echo_outcome = drive_virtual_clock(
        &echo_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "echo-mode".into(),
            echo_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("readEcho 20s read + 20s write succeeds under timeoutMs: 30000");
    assert_eq!(echo_outcome.steps_run, 1);
    assert_eq!(echo_clock.lock().unwrap().now_ms, 40_000);

    // SendOp with repeat: 4, timeoutMs: 20000: four 6 s replies (24 s total) succeed.
    let repeat_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let repeat_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&repeat_clock),
        (0..4)
            .map(|_| ScriptedFrameReply::Ok {
                delay_ms: 6_000,
                payload: None,
            })
            .collect(),
    ));
    let repeat_outcome = drive_virtual_clock(
        &repeat_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "repeat-mode".into(),
            repeat_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("four 6s repeated sendOp replies succeed under timeoutMs: 20000");
    assert_eq!(repeat_outcome.steps_run, 1);
    assert_eq!(repeat_clock.lock().unwrap().now_ms, 24_000);

    // SendOp with repeat: 4, timeoutMs: 20000 fails at 20,000 ms if one reply stalls.
    let stall_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let stall_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&stall_clock),
        vec![ScriptedFrameReply::Hang],
    ));
    let stall_error = drive_virtual_clock(
        &stall_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "repeat-mode".into(),
            stall_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("stalled repeated sendOp must fail at 20,000 ms");
    assert!(matches!(
        stall_error,
        PtpExecutorError::StepFailed {
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            ..
        }
    ));
    assert_eq!(stall_clock.lock().unwrap().now_ms, 20_000);
}

#[test]
fn get_prop_and_set_prop_runtime_respect_long_and_short_timeout_ms() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: PropTimeouts }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
operations:
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
  "0x1016": { name: SetDevicePropValue, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [long-get, short-get]
    entries:
      - to: long-get
        steps:
          - { getProp: "0xdf01", timeoutMs: 30000 }
      - to: short-get
        steps:
          - { getProp: "0xdf01", timeoutMs: 5000 }
    actions:
      keepalive:
        mode: ""
        initiator:
          params: [targetMode]
          steps:
            - { setProp: "0xdf01", value: { runtime: targetMode }, timeoutMs: 30000 }
      autofocusRelease:
        mode: ""
        initiator:
          params: [targetMode]
          steps:
            - { setProp: "0xdf01", value: { runtime: targetMode }, timeoutMs: 5000 }
modes:
  long-get: {}
  short-get: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // GetProp timeoutMs: 30000 waits past 10 s and succeeds at 15 s.
    let long_get_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let long_get_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&long_get_clock),
        vec![ScriptedFrameReply::Ok {
            delay_ms: 15_000,
            payload: Some(9u16.to_le_bytes().to_vec()),
        }],
    ));
    let outcome = drive_virtual_clock(
        &long_get_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "long-get".into(),
            long_get_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("getProp timeoutMs: 30000 succeeds at 15 s");
    assert_eq!(outcome.steps_run, 1);
    assert_eq!(long_get_clock.lock().unwrap().now_ms, 15_000);

    // GetProp timeoutMs: 5000 (< 10 s) times out at 5 s when silent.
    let short_get_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let short_get_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&short_get_clock),
        vec![ScriptedFrameReply::Hang],
    ));
    let error = drive_virtual_clock(
        &short_get_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "short-get".into(),
            short_get_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("getProp timeoutMs: 5000 times out at 5 s");
    assert!(matches!(
        error,
        PtpExecutorError::StepFailed {
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            ..
        }
    ));
    assert_eq!(short_get_clock.lock().unwrap().now_ms, 5_000);

    // SetPropRuntime timeoutMs: 30000 succeeds at 15 s.
    let runtime_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let runtime_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&runtime_clock),
        vec![ScriptedFrameReply::Ok {
            delay_ms: 15_000,
            payload: None,
        }],
    ));
    let request = ActionInvocationRequest {
        catalog_revision: store.action_catalog().revision,
        action_id: "keepalive".into(),
        connection: "legacy-app".into(),
        mode: String::new(),
        role: ActionRole::Initiator,
        parameters: vec![ActionArgument {
            name: "targetMode".into(),
            value: ActionValue::U64 { value: 9 },
        }],
    };
    let runtime_outcome = drive_virtual_clock(
        &runtime_clock,
        execute_initiator_action(
            Arc::clone(&store),
            request,
            runtime_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
        ),
    )
    .expect("setPropRuntime timeoutMs: 30000 succeeds at 15 s");
    assert_eq!(runtime_outcome.steps_run, 1);
    assert_eq!(runtime_clock.lock().unwrap().now_ms, 15_000);

    // SetPropRuntime timeoutMs: 5000 times out at 5 s when silent.
    let short_runtime_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let short_runtime_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&short_runtime_clock),
        vec![ScriptedFrameReply::Hang],
    ));
    let short_request = ActionInvocationRequest {
        catalog_revision: store.action_catalog().revision,
        action_id: "autofocusRelease".into(),
        connection: "legacy-app".into(),
        mode: String::new(),
        role: ActionRole::Initiator,
        parameters: vec![ActionArgument {
            name: "targetMode".into(),
            value: ActionValue::U64 { value: 9 },
        }],
    };
    let short_error = drive_virtual_clock(
        &short_runtime_clock,
        execute_initiator_action(
            store,
            short_request,
            short_runtime_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
        ),
    )
    .expect_err("setPropRuntime timeoutMs: 5000 times out at 5 s");
    assert!(matches!(
        short_error,
        PtpExecutorError::StepFailed {
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            ..
        }
    ));
    assert_eq!(short_runtime_clock.lock().unwrap().now_ms, 5_000);
}

#[test]
fn composite_step_budgets_cover_await_until_retry_sequential_if_and_loop() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: CompositeBudgets }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
  "0xd209": { name: readyState, type: u16, access: readOnly, initialValue: 0 }
operations:
  "0x1007": { name: GetObjectHandles, connections: [legacy-app] }
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
  "0x1016": { name: SetDevicePropValue, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [if-await, retry-mode, if-sequential, loop-mode]
    entries:
      - to: if-await
        steps:
          - if:
              slot: mode
              equals: 1
              then:
                - awaitUntil:
                    source: { poll: "0xd209" }
                    until: { prop: "0xd209", eq: 1 }
                    timeoutMs: 90000
                    intervalMs: 25000
      - to: retry-mode
        steps:
          - retry:
              whenResponseCodes: ["0x2019"]
              maxAttempts: 3
              retryDelayMs: 1000
              steps:
                - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
      - to: if-sequential
        steps:
          - if:
              slot: mode
              equals: 1
              then:
                - { setProp: "0xdf01", value: 5, timeoutMs: 40000 }
                - { setProp: "0xdf01", value: 9, timeoutMs: 40000 }
      - to: loop-mode
        steps:
          - sendOp: "0x1007"
            captures: [{ bind: handles, as: ptpU32Array }]
          - loop:
              forEach:
                in: handles
                bind: handle
                body:
                  - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
modes:
  if-await: {}
  retry-mode: {}
  if-sequential: {}
  loop-mode: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // 1. If wrapping AwaitUntil { timeoutMs: 90000 } succeeds at 75 s (past 60 s).
    let await_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let await_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&await_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 0,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 0,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 0,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 0,
                payload: Some(1u16.to_le_bytes().to_vec()),
            },
        ],
    ));
    let await_outcome = drive_virtual_clock(
        &await_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "if-await".into(),
            await_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 1,
            }],
        ),
    )
    .expect("if wrapping awaitUntil 90s must not clip at 60s");
    assert_eq!(await_outcome.steps_run, 2);
    assert_eq!(await_clock.lock().unwrap().now_ms, 75_000);

    // 2. Retry (maxAttempts: 3, retryDelayMs: 1000) wrapping setProp { timeoutMs: 30000 }
    //    succeeds on attempt 3 after two 25 s 0x2019 responses (77 s total).
    let retry_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let retry_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&retry_clock),
        vec![
            ScriptedFrameReply::Response {
                delay_ms: 25_000,
                code: ptp_core::codes::resp::DEVICE_BUSY,
            },
            ScriptedFrameReply::Response {
                delay_ms: 25_000,
                code: ptp_core::codes::resp::DEVICE_BUSY,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 25_000,
                payload: None,
            },
        ],
    ));
    let retry_outcome = drive_virtual_clock(
        &retry_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "retry-mode".into(),
            retry_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("retry budget covers 3 attempts + retry delays (77s total)");
    assert_eq!(retry_outcome.steps_run, 2);
    assert_eq!(retry_clock.lock().unwrap().now_ms, 77_000);

    // 3. If wrapping two sequential setProp { timeoutMs: 40000 } taking 35 s each (70 s total).
    let seq_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let seq_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&seq_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 35_000,
                payload: None,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 35_000,
                payload: None,
            },
        ],
    ));
    let seq_outcome = drive_virtual_clock(
        &seq_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "if-sequential".into(),
            seq_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 1,
            }],
        ),
    )
    .expect("sequential 40s steps inside if succeed in 70s total");
    assert_eq!(seq_outcome.steps_run, 3);
    assert_eq!(seq_clock.lock().unwrap().now_ms, 70_000);

    // 4. Loop over 3 items wrapping setProp { timeoutMs: 30000 } taking 25 s each (75 s total).
    let mut handles_payload = Vec::new();
    handles_payload.extend_from_slice(&3u32.to_le_bytes());
    for handle in [1u32, 2, 3] {
        handles_payload.extend_from_slice(&handle.to_le_bytes());
    }
    let loop_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let loop_transport = Arc::new(ScriptedClockFrameTransport::new(
        Arc::clone(&loop_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 0,
                payload: Some(handles_payload),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 25_000,
                payload: None,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 25_000,
                payload: None,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 25_000,
                payload: None,
            },
        ],
    ));
    let loop_outcome = drive_virtual_clock(
        &loop_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "loop-mode".into(),
            loop_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("3-iteration loop of 25s steps under timeoutMs: 30000 succeeds in 75s");
    assert_eq!(loop_outcome.steps_run, 5);
    assert_eq!(loop_clock.lock().unwrap().now_ms, 75_000);
}

struct VirtualClockTxnTransport {
    clock: Arc<Mutex<VirtualClockState>>,
    reply_delay_ms: Option<u64>,
    calls: Mutex<Vec<(u16, Vec<u32>, u32)>>,
}

impl VirtualClockTxnTransport {
    fn new(clock: Arc<Mutex<VirtualClockState>>, reply_delay_ms: Option<u64>) -> Self {
        Self {
            clock,
            reply_delay_ms,
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl PtpTransactionTransport for VirtualClockTxnTransport {
    async fn execute(
        &self,
        opcode: u16,
        params: Vec<u32>,
        _data_out: Option<Vec<u8>>,
        timeout_ms: u32,
    ) -> Result<PtpTransactionResult, PtpTransactionError> {
        self.calls
            .lock()
            .unwrap()
            .push((opcode, params, timeout_ms));
        match self.reply_delay_ms {
            Some(delay_ms) => {
                VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                Ok(PtpTransactionResult {
                    response_code: ptp_core::codes::resp::OK,
                    params: Vec::new(),
                    data_in: None,
                })
            }
            None => futures::future::pending().await,
        }
    }

    async fn read_partial_object(
        &self,
        _handle: u32,
        _offset: u64,
        _length: u32,
        _timeout_ms: u32,
    ) -> Result<Vec<u8>, PtpTransactionError> {
        unreachable!()
    }

    async fn next_event(
        &self,
        _event_code: u16,
    ) -> Result<PtpTransactionEvent, PtpTransactionError> {
        unreachable!()
    }

    async fn shutdown(&self) -> Result<(), PtpTransactionError> {
        Ok(())
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransactionError> {
        VirtualClockTimer::schedule(Arc::clone(&self.clock), u64::from(ms), true).await;
        Ok(())
    }
}

#[test]
fn transaction_seam_virtual_clock_enforces_long_and_short_step_timeout_ms() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: TxnVirtualClock }
properties:
  "0xdf01": { name: functionMode, type: u16, access: readWrite, initialValue: 0 }
operations:
  "0x1016": { name: SetDevicePropValue, connections: [daemon-link] }
connections:
  daemon-link:
    kind: usb
    session: { ownership: daemonAttached }
    modes: [long-mode, short-mode]
    entries:
      - to: long-mode
        steps:
          - { setProp: "0xdf01", value: 9, timeoutMs: 30000 }
      - to: short-mode
        steps:
          - { setProp: "0xdf01", value: 9, timeoutMs: 5000 }
modes:
  long-mode: {}
  short-mode: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // Delayed reply at 15 s succeeds under timeoutMs: 30000.
    let ok_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let ok_transport = Arc::new(VirtualClockTxnTransport::new(
        Arc::clone(&ok_clock),
        Some(15_000),
    ));
    let outcome = drive_virtual_clock(
        &ok_clock,
        run_mode_entry_txn(
            Arc::clone(&store),
            "daemon-link".into(),
            None,
            "long-mode".into(),
            ok_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("txn execute reply at 15s succeeds under timeoutMs: 30000");
    assert_eq!(outcome.steps_run, 1);
    assert_eq!(ok_clock.lock().unwrap().now_ms, 15_000);
    assert_eq!(
        *ok_transport.calls.lock().unwrap(),
        vec![(0x1016, vec![0xdf01], 30_000)]
    );

    // Stalled execute under timeoutMs: 30000 fails at 30,000 ms via sleep.
    let long_stall_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let long_stall_transport = Arc::new(VirtualClockTxnTransport::new(
        Arc::clone(&long_stall_clock),
        None,
    ));
    let long_error = drive_virtual_clock(
        &long_stall_clock,
        run_mode_entry_txn(
            Arc::clone(&store),
            "daemon-link".into(),
            None,
            "long-mode".into(),
            long_stall_transport,
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("stalled txn execute must time out at 30,000 ms");
    assert!(matches!(
        long_error,
        PtpExecutorError::StepFailed {
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            ref detail,
            ..
        } if detail.contains("30000ms")
    ));
    assert_eq!(long_stall_clock.lock().unwrap().now_ms, 30_000);

    // Stalled execute under short timeoutMs: 5000 (< 10 s) fails at 5,000 ms.
    let short_stall_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let short_stall_transport = Arc::new(VirtualClockTxnTransport::new(
        Arc::clone(&short_stall_clock),
        None,
    ));
    let short_error = drive_virtual_clock(
        &short_stall_clock,
        run_mode_entry_txn(
            store,
            "daemon-link".into(),
            None,
            "short-mode".into(),
            short_stall_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("stalled txn execute under timeoutMs: 5000 must time out at 5,000 ms");
    assert!(matches!(
        short_error,
        PtpExecutorError::StepFailed {
            kind: ExecutorStepFailureKind::DeadlineExceeded,
            ref detail,
            ..
        } if detail.contains("5000ms")
    ));
    assert_eq!(short_stall_clock.lock().unwrap().now_ms, 5_000);
    assert_eq!(
        *short_stall_transport.calls.lock().unwrap(),
        vec![(0x1016, vec![0xdf01], 5_000)]
    );
}

struct PendingReadGuard<'a> {
    counter: &'a AtomicUsize,
    completed: bool,
}

impl<'a> PendingReadGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        Self {
            counter,
            completed: false,
        }
    }

    fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for PendingReadGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.counter.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct ReplyTrackingClockTransport {
    clock: Arc<Mutex<VirtualClockState>>,
    replies: Mutex<VecDeque<ScriptedFrameReply>>,
    pending_frames: Mutex<VecDeque<Vec<u8>>>,
    event_delay_ms: Option<u64>,
    next_txn: AtomicUsize,
    last_txn: AtomicUsize,
    last_op: AtomicUsize,
    commands_sent: AtomicUsize,
    responses_completed: AtomicUsize,
    dropped_command_reads: AtomicUsize,
    dropped_event_reads: AtomicUsize,
}

impl ReplyTrackingClockTransport {
    fn new(
        clock: Arc<Mutex<VirtualClockState>>,
        replies: Vec<ScriptedFrameReply>,
        event_delay_ms: Option<u64>,
    ) -> Self {
        Self {
            clock,
            replies: Mutex::new(replies.into()),
            pending_frames: Mutex::new(VecDeque::new()),
            event_delay_ms,
            next_txn: AtomicUsize::new(1),
            last_txn: AtomicUsize::new(0),
            last_op: AtomicUsize::new(0),
            commands_sent: AtomicUsize::new(0),
            responses_completed: AtomicUsize::new(0),
            dropped_command_reads: AtomicUsize::new(0),
            dropped_event_reads: AtomicUsize::new(0),
        }
    }

    fn commands_sent(&self) -> usize {
        self.commands_sent.load(Ordering::SeqCst)
    }

    fn responses_completed(&self) -> usize {
        self.responses_completed.load(Ordering::SeqCst)
    }

    fn dropped_command_reads(&self) -> usize {
        self.dropped_command_reads.load(Ordering::SeqCst)
    }

    fn dropped_event_reads(&self) -> usize {
        self.dropped_event_reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl PtpExecutorTransport for ReplyTrackingClockTransport {
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Ok(())
    }

    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        let txn = self.next_txn.fetch_add(1, Ordering::SeqCst);
        self.last_txn.store(txn, Ordering::SeqCst);
        Ok(txn as u32)
    }

    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        if let Ok(PtpIpPacket::OperationRequest(req)) = protocol_primitives::usb_ptp::decode(&frame)
        {
            self.last_op.store(req.code as usize, Ordering::SeqCst);
            self.commands_sent.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        let guard = PendingReadGuard::new(&self.dropped_command_reads);
        if let Some(frame) = self.pending_frames.lock().unwrap().pop_front() {
            if matches!(
                protocol_primitives::usb_ptp::decode(&frame),
                Ok(PtpIpPacket::OperationResponse(_))
            ) {
                self.responses_completed.fetch_add(1, Ordering::SeqCst);
            }
            guard.complete();
            return Ok(frame);
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedFrameReply::Hang);
        let txn = self.last_txn.load(Ordering::SeqCst) as u32;
        let op = self.last_op.load(Ordering::SeqCst) as u16;
        let frame = match reply {
            ScriptedFrameReply::Ok { delay_ms, payload } => {
                if delay_ms > 0 {
                    VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                }
                let ok_frame = protocol_primitives::usb_ptp::encode(
                    &PtpIpPacket::OperationResponse(ptp_core::OperationResponse {
                        code: ptp_core::codes::resp::OK,
                        transaction_id: txn,
                        params: Vec::new(),
                    }),
                )
                .expect("encode OK");
                if let Some(bytes) = payload {
                    let data_frame = protocol_primitives::usb_ptp::encode_data(op, txn, &bytes);
                    self.pending_frames.lock().unwrap().push_back(ok_frame);
                    data_frame
                } else {
                    self.responses_completed.fetch_add(1, Ordering::SeqCst);
                    ok_frame
                }
            }
            ScriptedFrameReply::Response { delay_ms, code } => {
                if delay_ms > 0 {
                    VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
                }
                self.responses_completed.fetch_add(1, Ordering::SeqCst);
                protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationResponse(
                    ptp_core::OperationResponse {
                        code,
                        transaction_id: txn,
                        params: Vec::new(),
                    },
                ))
                .expect("encode response")
            }
            ScriptedFrameReply::Hang => futures::future::pending().await,
        };
        guard.complete();
        Ok(frame)
    }

    async fn next_event_frame(&self, event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        let guard = PendingReadGuard::new(&self.dropped_event_reads);
        let delay_ms = match self.event_delay_ms {
            Some(ms) => ms,
            None => futures::future::pending().await,
        };
        if delay_ms > 0 {
            VirtualClockTimer::schedule(Arc::clone(&self.clock), delay_ms, false).await;
        }
        let frame =
            protocol_primitives::usb_ptp::encode(&PtpIpPacket::Event(ptp_core::EventPacket {
                code: event_code,
                transaction_id: 0,
                params: Vec::new(),
            }))
            .expect("encode event");
        guard.complete();
        Ok(frame)
    }

    async fn close_command_channel(
        &self,
        _transport_close_frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        unreachable!()
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        unreachable!()
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        VirtualClockTimer::schedule(Arc::clone(&self.clock), u64::from(ms), true).await;
        Ok(())
    }
}

fn await_poll_timing_store() -> Arc<ConfigStore> {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: AwaitPollTiming }
properties:
  "0xd209": { name: autofocusResult, type: u16, access: readOnly, initialValue: 0 }
operations:
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app, best-effort-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [poll-mode, event-mode]
    entries:
      - to: poll-mode
        steps:
          - awaitUntil:
              source: { poll: "0xd209" }
              until: { prop: "0xd209", eq: 1 }
              timeoutMs: 250
              intervalMs: 100
            captures: [{ bind: autofocusResult, as: propValue }]
      - to: event-mode
        steps:
          - awaitUntil:
              source: { event: { code: "0xc005", thenPoll: "0xd209" } }
              until: { prop: "0xd209", eq: 1 }
              timeoutMs: 250
              intervalMs: 100
  best-effort-app:
    commandFraming: usb
    eventFraming: usb
    eventDelivery: bestEffort
    modes: [event-mode]
    entries:
      - to: event-mode
        steps:
          - awaitUntil:
              source: { event: { code: "0xc005", thenPoll: "0xd209" } }
              until: { prop: "0xd209", eq: 1 }
              timeoutMs: 250
              intervalMs: 100
modes:
  poll-mode: {}
  event-mode: {}
"#;
    ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads")
}

#[test]
fn await_until_poll_drains_in_flight_reply_before_returning_deadline() {
    let store = await_poll_timing_store();

    // Poll 1: t=0..80 (non-matching), sleep: t=80..180, Poll 2: t=180..300 (non-matching).
    // Outer timeoutMs=250 expires mid-reply on Poll 2; executor must finish draining Poll 2
    // before returning Deadline, leaving zero orphaned replies on the command stream.
    let clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 80,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 120,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 10,
                payload: Some(1u16.to_le_bytes().to_vec()),
            },
        ],
        None,
    ));
    let error = drive_virtual_clock(
        &clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "poll-mode".into(),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("non-matching reply past outer budget must return Deadline");
    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(clock.lock().unwrap().now_ms, 300);
    assert_eq!(transport.commands_sent(), 2);
    assert_eq!(transport.responses_completed(), 2);
    assert_eq!(transport.dropped_command_reads(), 0);

    // If the final in-flight reply satisfies the predicate, succeed cleanly instead of
    // discarding a valid matching reply.
    let match_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let match_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&match_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 80,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 120,
                payload: Some(1u16.to_le_bytes().to_vec()),
            },
        ],
        None,
    ));
    let outcome = drive_virtual_clock(
        &match_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "poll-mode".into(),
            match_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect("matching in-flight reply must succeed");
    assert_eq!(match_clock.lock().unwrap().now_ms, 300);
    assert_eq!(match_transport.commands_sent(), 2);
    assert_eq!(match_transport.responses_completed(), 2);
    assert_eq!(match_transport.dropped_command_reads(), 0);
    assert!(outcome.scope.iter().any(|value| {
        value.key == "autofocusResult" && matches!(value.value, ActionValue::U64 { value: 1 })
    }));
}

#[test]
fn await_until_hung_leaf_poll_fails_at_per_op_deadline() {
    let store = await_poll_timing_store();
    let clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&clock),
        vec![ScriptedFrameReply::Hang],
        None,
    ));
    let error = drive_virtual_clock(
        &clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "poll-mode".into(),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("hung leaf poll must fail at its per-op deadline");
    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("10000ms")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(clock.lock().unwrap().now_ms, 10_000);
    assert_eq!(transport.commands_sent(), 1);
    assert_eq!(transport.responses_completed(), 0);
    assert_eq!(transport.dropped_command_reads(), 1);
}

#[test]
fn await_until_inter_poll_sleep_and_event_wait_stop_promptly_at_outer_budget() {
    let store = await_poll_timing_store();

    // 1. Inter-poll sleep bounded by outer timeoutMs=250:
    // Poll 1: 0..80, sleep: 80..180, Poll 2: 180..220, next 100ms sleep stops at t=250.
    let sleep_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let sleep_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&sleep_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 80,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 40,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 10,
                payload: Some(1u16.to_le_bytes().to_vec()),
            },
        ],
        None,
    ));
    let sleep_err = drive_virtual_clock(
        &sleep_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "poll-mode".into(),
            sleep_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("inter-poll sleep must stop at outer budget");
    assert!(
        matches!(
            sleep_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {sleep_err:?}"
    );
    assert_eq!(sleep_clock.lock().unwrap().now_ms, 250);
    assert_eq!(sleep_transport.commands_sent(), 2);
    assert_eq!(sleep_transport.responses_completed(), 2);
    assert_eq!(sleep_transport.dropped_command_reads(), 0);

    // 2. Reliable event-source awaitUntil stops promptly at outer timeoutMs=250.
    let event_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let event_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&event_clock),
        Vec::new(),
        None,
    ));
    let event_err = drive_virtual_clock(
        &event_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "event-mode".into(),
            event_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("event-source await must stop at outer budget");
    assert!(
        matches!(
            event_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {event_err:?}"
    );
    assert_eq!(event_clock.lock().unwrap().now_ms, 250);
    assert_eq!(event_transport.dropped_event_reads(), 1);
    assert_eq!(event_transport.commands_sent(), 0);

    // 3. Best-effort event-source awaitUntil whose outer budget (< 10s per-op event wait)
    // expires stops at outer budget instead of falling through to thenPoll.
    let best_effort_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let best_effort_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&best_effort_clock),
        Vec::new(),
        None,
    ));
    let best_effort_err = drive_virtual_clock(
        &best_effort_clock,
        run_mode_entry(
            store,
            "best-effort-app".into(),
            None,
            "event-mode".into(),
            best_effort_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("outer budget expiry on bestEffort event wait must not fall through to thenPoll");
    assert!(
        matches!(
            best_effort_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {best_effort_err:?}"
    );
    assert_eq!(best_effort_clock.lock().unwrap().now_ms, 250);
    assert_eq!(best_effort_transport.dropped_event_reads(), 1);
    assert_eq!(best_effort_transport.commands_sent(), 0);
}

#[test]
fn await_until_event_then_poll_drains_in_flight_poll_reply_before_deadline() {
    let store = await_poll_timing_store();

    // Event arrives at t=180, thenPoll sends GetDevicePropValue at t=180 whose
    // non-matching reply arrives at t=300 (past outer timeoutMs=250).
    let clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&clock),
        vec![ScriptedFrameReply::Ok {
            delay_ms: 120,
            payload: Some(0u16.to_le_bytes().to_vec()),
        }],
        Some(180),
    ));
    let error = drive_virtual_clock(
        &clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "event-mode".into(),
            transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("non-matching thenPoll reply past outer budget must return Deadline");
    assert!(
        matches!(
            error,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(clock.lock().unwrap().now_ms, 300);
    assert_eq!(transport.commands_sent(), 1);
    assert_eq!(transport.responses_completed(), 1);
    assert_eq!(transport.dropped_command_reads(), 0);
    assert_eq!(transport.dropped_event_reads(), 0);
}

#[test]
fn await_until_composite_if_headroom_covers_in_flight_poll_and_long_on_each() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: CompositeAwaitHeadroom }
properties:
  "0xd209": { name: autofocusResult, type: u16, access: readOnly, initialValue: 0 }
operations:
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
  "0x9006": { name: KeepBusy, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [if-poll, if-on-each]
    entries:
      - to: if-poll
        steps:
          - if:
              slot: mode
              equals: 1
              then:
                - awaitUntil:
                    source: { poll: "0xd209" }
                    until: { prop: "0xd209", eq: 1 }
                    timeoutMs: 65000
                    intervalMs: 60000
      - to: if-on-each
        steps:
          - if:
              slot: mode
              equals: 1
              then:
                - awaitUntil:
                    source: { poll: "0xd209" }
                    until: { prop: "0xd209", eq: 1 }
                    timeoutMs: 55000
                    intervalMs: 50000
                    onEach:
                      - { sendOp: "0x9006", timeoutMs: 20000 }
modes:
  if-poll: {}
  if-on-each: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // 1. If wrapping poll awaitUntil { timeoutMs: 65000 }:
    // Poll 1: 0..4500, sleep: 4500..64500, Poll 2: 64500..66500 (past 65000).
    // Without poll headroom on step_budget_ms, the enclosing If clips Poll 2 at 65000.
    let poll_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let poll_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&poll_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 4_500,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 2_000,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
        ],
        None,
    ));
    let poll_err = drive_virtual_clock(
        &poll_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "if-poll".into(),
            poll_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 1,
            }],
        ),
    )
    .expect_err("enclosing if must let final in-flight poll drain before await deadline");
    assert!(
        matches!(
            poll_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 65000ms")
        ),
        "unexpected error: {poll_err:?}"
    );
    assert_eq!(poll_clock.lock().unwrap().now_ms, 66_500);
    assert_eq!(poll_transport.commands_sent(), 2);
    assert_eq!(poll_transport.responses_completed(), 2);
    assert_eq!(poll_transport.dropped_command_reads(), 0);

    // 2. If wrapping poll awaitUntil { timeoutMs: 55000, onEach: [sendOp timeoutMs: 20000] }:
    // Poll 1: 0..1000, onEach 1: 1000..4000, sleep: 4000..54000,
    // Poll 2: 54000..54500, onEach 2: 54500..69500 (past 55000 and past 65000).
    // Without onEach headroom on step_budget_ms, the enclosing If clips onEach 2 at 65000.
    let on_each_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let on_each_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&on_each_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 1_000,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 3_000,
                payload: None,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 500,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 15_000,
                payload: None,
            },
        ],
        None,
    ));
    let on_each_err = drive_virtual_clock(
        &on_each_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "if-on-each".into(),
            on_each_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            vec![PtpRuntimeValue {
                key: "mode".into(),
                value: 1,
            }],
        ),
    )
    .expect_err("enclosing if must let long in-flight onEach step drain before await deadline");
    assert!(
        matches!(
            on_each_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 55000ms")
        ),
        "unexpected error: {on_each_err:?}"
    );
    assert_eq!(on_each_clock.lock().unwrap().now_ms, 69_500);
    assert_eq!(on_each_transport.commands_sent(), 4);
    assert_eq!(on_each_transport.responses_completed(), 4);
    assert_eq!(on_each_transport.dropped_command_reads(), 0);
}

#[test]
fn await_until_on_each_in_flight_drains_cleanly_and_exact_boundary_stops() {
    let yaml = r#"schema: camera-config/v1
camera: { manufacturer: Test, model: AwaitOnEachAndBoundary }
properties:
  "0xd209": { name: autofocusResult, type: u16, access: readOnly, initialValue: 0 }
operations:
  "0x1015": { name: GetDevicePropValue, connections: [legacy-app] }
  "0x9006": { name: FirstOnEach, connections: [legacy-app] }
  "0x9007": { name: SecondOnEach, connections: [legacy-app] }
connections:
  legacy-app:
    commandFraming: usb
    eventFraming: usb
    modes: [on-each-mode, boundary-mode]
    entries:
      - to: on-each-mode
        steps:
          - awaitUntil:
              source: { poll: "0xd209" }
              until: { prop: "0xd209", eq: 1 }
              timeoutMs: 250
              intervalMs: 100
              onEach:
                - { sendOp: "0x9006" }
                - { sendOp: "0x9007" }
      - to: boundary-mode
        steps:
          - awaitUntil:
              source: { poll: "0xd209" }
              until: { prop: "0xd209", eq: 1 }
              timeoutMs: 250
              intervalMs: 100
modes:
  on-each-mode: {}
  boundary-mode: {}
"#;
    let store = ConfigStore::from_bundle(yaml.into(), None).expect("manifest loads");

    // 1. onEach[0] in flight when outer timeoutMs=250 expires:
    // Poll 1: 0..100 (non-matching), onEach[0]: 100..300 (drains cleanly),
    // onEach[1] must NOT start.
    let on_each_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let on_each_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&on_each_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 100,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 200,
                payload: None,
            },
            ScriptedFrameReply::Ok {
                delay_ms: 10,
                payload: None,
            },
        ],
        None,
    ));
    let on_each_err = drive_virtual_clock(
        &on_each_clock,
        run_mode_entry(
            Arc::clone(&store),
            "legacy-app".into(),
            None,
            "on-each-mode".into(),
            on_each_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("in-flight onEach step must drain before await deadline");
    assert!(
        matches!(
            on_each_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {on_each_err:?}"
    );
    assert_eq!(on_each_clock.lock().unwrap().now_ms, 300);
    assert_eq!(on_each_transport.commands_sent(), 2);
    assert_eq!(on_each_transport.responses_completed(), 2);
    assert_eq!(on_each_transport.dropped_command_reads(), 0);

    // 2. Non-matching poll finishing at exact boundary t == timeoutMs (250ms):
    // returns Deadline immediately at t=250 with no sleep or second poll.
    let boundary_clock = Arc::new(Mutex::new(VirtualClockState::default()));
    let boundary_transport = Arc::new(ReplyTrackingClockTransport::new(
        Arc::clone(&boundary_clock),
        vec![
            ScriptedFrameReply::Ok {
                delay_ms: 250,
                payload: Some(0u16.to_le_bytes().to_vec()),
            },
            ScriptedFrameReply::Ok {
                delay_ms: 10,
                payload: Some(1u16.to_le_bytes().to_vec()),
            },
        ],
        None,
    ));
    let boundary_err = drive_virtual_clock(
        &boundary_clock,
        run_mode_entry(
            store,
            "legacy-app".into(),
            None,
            "boundary-mode".into(),
            boundary_transport.clone(),
            Arc::new(Reports::default()),
            Arc::new(Activities::default()),
            Vec::new(),
        ),
    )
    .expect_err("exact-boundary non-matching poll must stop without another iteration");
    assert!(
        matches!(
            boundary_err,
            PtpExecutorError::StepFailed {
                kind: ExecutorStepFailureKind::DeadlineExceeded,
                ref detail,
                ..
            } if detail.contains("await deadline exceeded after 250ms")
        ),
        "unexpected error: {boundary_err:?}"
    );
    assert_eq!(boundary_clock.lock().unwrap().now_ms, 250);
    assert_eq!(boundary_transport.commands_sent(), 1);
    assert_eq!(boundary_transport.responses_completed(), 1);
    assert_eq!(boundary_transport.dropped_command_reads(), 0);
}
