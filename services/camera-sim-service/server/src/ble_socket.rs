//! Opt-in BLE socket (`ptpsim-ble/1`): serves the in-memory GATT responder to
//! a client that has no Bluetooth radio. The protocol, the scenario format and
//! the limits are specified in `docs/TRANSPORTS.md` "BLE socket".
//!
//! The wire carries opaque UUIDs and bytes. A scenario resolves symbolic GATT
//! names through the manufacturer index. Values come from the scenario or the
//! loaded camera manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use camera_config::index::{CccdMode, ResolvedManufacturerIndex};
use camera_config::{parse_hex_bytes, CameraManifest};
use camera_sim::{BleError, BleEvent, BleResponder, SharedLink};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{watch, Notify};
use tokio::time::{Duration, Instant};

pub const PROTOCOL: &str = "ptpsim-ble";
pub const PROTOCOL_VERSION: u64 = 1;
pub const SCENARIO_SCHEMA: &str = "ptpsim-ble-scenario/v1";
/// The only scenario provenance accepted today: every served value is
/// scripted for simulation.
pub const SCENARIO_PROVENANCE: &str = "test-scripted";

const MAX_LINE_BYTES: usize = 64 * 1024;
/// A client that closes its connection and immediately reconnects can arrive
/// before the server has seen the close. Wait this long for the earlier
/// connection to finish before refusing the new one as busy.
const BUSY_GRACE: Duration = Duration::from_millis(500);

/// The advertisement a scanning client sees for one simulated peripheral.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleAdvert {
    pub service_uuids: Vec<String>,
    /// The raw advertised field: 2-byte little-endian company ID, then the
    /// payload.
    pub manufacturer_data: Vec<u8>,
    pub local_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatedPeripheral {
    /// Stable peripheral identifier, an uppercase RFC 4122 UUID string.
    pub id: String,
    pub advert: BleAdvert,
}

type ResponderFactory = Arc<dyn Fn() -> BleResponder + Send + Sync>;

/// What the socket serves: the advertised peripherals, the connect result,
/// and a factory that builds a fresh scripted responder for each accepted
/// connection.
#[derive(Clone)]
pub struct BleScenario {
    peripherals: Vec<SimulatedPeripheral>,
    advert_stages: BTreeMap<String, BTreeMap<usize, BleAdvert>>,
    transfer_values: BTreeMap<String, TransferTriggerValues>,
    repeated_notifications: Vec<RepeatedNotification>,
    mtu: u16,
    peripheral_name: Option<String>,
    factory: ResponderFactory,
    peer_disconnects: Vec<PeerDisconnectTrigger>,
    ap_client_wait_timeout: Option<Duration>,
    /// The engine link the scenario's arming writes reach. Each BLE
    /// connection clears its prep flag when it starts.
    link: Option<SharedLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioError(String);

impl std::fmt::Display for ScenarioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScenarioError {}

fn scenario_error(message: impl Into<String>) -> ScenarioError {
    ScenarioError(message.into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScenarioFile {
    schema: String,
    provenance: String,
    index: PathBuf,
    model: String,
    mtu: u16,
    #[serde(default)]
    peripheral_name: Option<String>,
    #[serde(default)]
    arming: Option<ArmingFile>,
    peripherals: Vec<PeripheralFile>,
    #[serde(default)]
    reads: BTreeMap<String, ValueFile>,
    #[serde(default)]
    notifications: Vec<NotificationFile>,
    #[serde(default)]
    peer_disconnects: Vec<PeerDisconnectFile>,
    #[serde(default)]
    pairing_key_gate: Option<PairingKeyGateFile>,
    #[serde(default)]
    ap_client_wait: Option<ApClientWaitFile>,
    #[serde(default)]
    camera_initiated_transfer: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApClientWaitFile {
    launch: String,
    ap_state: String,
    timeout_ms: u64,
    #[serde(default)]
    launch_value: Option<ValueFile>,
    #[serde(default)]
    launched: Option<ValueFile>,
    #[serde(default)]
    expired: Option<ValueFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairingKeyGateFile {
    gatt: String,
    key: ValueFile,
    #[serde(default)]
    ungated: Vec<String>,
    #[serde(default)]
    locked_att_errors: BTreeMap<String, u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ArmingFile {
    #[serde(default)]
    prep: Option<String>,
    #[serde(default)]
    launch: Option<String>,
    #[serde(default)]
    device_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeripheralFile {
    id: String,
    advert: AdvertFile,
    #[serde(default)]
    advert_after_peer_disconnects: BTreeMap<usize, AdvertFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdvertFile {
    #[serde(default)]
    service_uuids: Vec<String>,
    #[serde(default)]
    manufacturer_data: String,
    local_name: Option<String>,
}

impl AdvertFile {
    fn decode(&self, id: &str) -> Result<BleAdvert, ScenarioError> {
        let service_uuids = self
            .service_uuids
            .iter()
            .map(|uuid| {
                canonical_uuid(uuid).ok_or_else(|| {
                    scenario_error(format!("advert service UUID '{uuid}' is not a UUID"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let manufacturer_data = decode_hex(&self.manufacturer_data).ok_or_else(|| {
            scenario_error(format!("peripheral '{id}': invalid manufacturerData hex"))
        })?;
        Ok(BleAdvert {
            service_uuids,
            manufacturer_data,
            local_name: self.local_name.clone(),
        })
    }
}

/// `{ hex: "..." }` or `{ utf8: "..." }`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValueFile {
    #[serde(default)]
    hex: Option<String>,
    #[serde(default)]
    utf8: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NotificationFile {
    gatt: String,
    #[serde(default)]
    after_fenced_write: Option<FencedWriteFile>,
    #[serde(default)]
    after_each_fenced_write: Option<String>,
    #[serde(default)]
    hex: Option<String>,
    #[serde(default)]
    utf8: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FencedWriteFile {
    gatt: String,
    ordinal: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeerDisconnectFile {
    after_read: Option<String>,
    #[serde(default)]
    await_disconnect: bool,
}

#[derive(Clone)]
enum PeerDisconnectTrigger {
    AfterRead(String),
    AwaitDisconnect,
}

#[derive(Clone)]
struct TransferTriggerValues {
    baseline: Vec<u8>,
    triggered: Vec<u8>,
}

impl TransferTriggerValues {
    fn current(&self, active: bool) -> &[u8] {
        if active {
            &self.triggered
        } else {
            &self.baseline
        }
    }
}

struct ScriptedNotification {
    uuid: String,
    after_fenced_write: Option<(String, u32)>,
    payload: Vec<u8>,
}

#[derive(Clone)]
struct RepeatedNotification {
    write_uuid: String,
    notify_uuid: String,
    payload: Vec<u8>,
}

struct ScriptedPairingKeyGate {
    key_uuid: String,
    expected_key: Vec<u8>,
    ungated: Vec<String>,
    locked_att_errors: BTreeMap<String, u8>,
}

struct ScriptedApClientWait {
    launch_uuid: String,
    launch_value: Option<Vec<u8>>,
    ap_state_uuid: String,
    launched_value: Vec<u8>,
    expired_value: Vec<u8>,
}

impl BleScenario {
    /// A scenario from already-resolved values. `factory` runs once per
    /// accepted connection.
    pub fn new(
        peripherals: Vec<SimulatedPeripheral>,
        mtu: u16,
        peripheral_name: Option<String>,
        factory: impl Fn() -> BleResponder + Send + Sync + 'static,
    ) -> Self {
        let peripherals = peripherals
            .into_iter()
            .map(|peripheral| SimulatedPeripheral {
                id: peripheral.id.to_ascii_uppercase(),
                advert: BleAdvert {
                    service_uuids: peripheral
                        .advert
                        .service_uuids
                        .iter()
                        .map(|uuid| uuid.to_ascii_uppercase())
                        .collect(),
                    manufacturer_data: peripheral.advert.manufacturer_data,
                    local_name: peripheral.advert.local_name,
                },
            })
            .collect();
        BleScenario {
            peripherals,
            advert_stages: BTreeMap::new(),
            transfer_values: BTreeMap::new(),
            repeated_notifications: Vec::new(),
            mtu,
            peripheral_name,
            factory: Arc::new(factory),
            peer_disconnects: Vec::new(),
            ap_client_wait_timeout: None,
            link: None,
        }
    }

    /// Parse a `ptpsim-ble-scenario/v1` file. Symbolic GATT names resolve
    /// through the named model in the scenario's manufacturer index; the
    /// responder's arming and device-name writes are wired to `link`.
    pub fn load(path: &Path, link: SharedLink) -> Result<Self, ScenarioError> {
        Self::load_with_manifest(path, link, None)
    }

    pub(crate) fn load_with_manifest(
        path: &Path,
        link: SharedLink,
        runtime: Option<(&CameraManifest, &str)>,
    ) -> Result<Self, ScenarioError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| scenario_error(format!("read {}: {e}", path.display())))?;
        let file: ScenarioFile = serde_yaml::from_str(&text)
            .map_err(|e| scenario_error(format!("parse {}: {e}", path.display())))?;
        if file.schema != SCENARIO_SCHEMA {
            return Err(scenario_error(format!(
                "unsupported scenario schema '{}' (expected {SCENARIO_SCHEMA})",
                file.schema
            )));
        }
        if file.provenance != SCENARIO_PROVENANCE {
            return Err(scenario_error(format!(
                "unsupported scenario provenance '{}' (expected {SCENARIO_PROVENANCE})",
                file.provenance
            )));
        }
        let index_path = path.parent().unwrap_or(Path::new(".")).join(&file.index);
        let index_text = std::fs::read_to_string(&index_path)
            .map_err(|e| scenario_error(format!("read {}: {e}", index_path.display())))?;
        let index = ResolvedManufacturerIndex::from_yaml(&index_text)
            .map_err(|e| scenario_error(format!("load {}: {e}", index_path.display())))?;
        let model = index
            .models
            .into_iter()
            .find(|model| model.id == file.model)
            .ok_or_else(|| scenario_error(format!("model '{}' not in the index", file.model)))?;
        let gatt = model
            .ble
            .ok_or_else(|| scenario_error(format!("model '{}' has no BLE block", file.model)))?
            .gatt
            .into_iter()
            .map(|(name, uuid)| {
                // Client UUIDs are uppercased before lookup, so the catalog
                // uses the same canonical form.
                canonical_uuid(&uuid)
                    .map(|uuid| (name.clone(), uuid))
                    .ok_or_else(|| {
                        scenario_error(format!("GATT name '{name}' has a malformed UUID '{uuid}'"))
                    })
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let resolve = |name: &str| {
            gatt.get(name).cloned().ok_or_else(|| {
                scenario_error(format!(
                    "unknown GATT name '{name}' for model '{}'",
                    file.model
                ))
            })
        };
        let resolve_or_uuid = |name: &str| match canonical_uuid(name) {
            Some(uuid) => Ok(uuid),
            None => resolve(name),
        };

        let mut transfer_values = BTreeMap::new();
        if file.camera_initiated_transfer {
            let (manifest, connection) = runtime.ok_or_else(|| {
                scenario_error("cameraInitiatedTransfer needs a running manifest")
            })?;
            let transfer = manifest
                .camera_initiated_transfer
                .as_ref()
                .filter(|transfer| transfer.handoff.connection == connection)
                .ok_or_else(|| {
                    scenario_error(format!(
                        "the running manifest has no camera-initiated transfer on '{connection}'"
                    ))
                })?;
            if transfer.trigger.states.is_empty() {
                return Err(scenario_error(
                    "cameraInitiatedTransfer needs at least one trigger characteristic",
                ));
            }
            for state in &transfer.trigger.states {
                let uuid = resolve_or_uuid(&state.gatt)?;
                let first_value = |values: &[String], kind: &str| {
                    values
                        .first()
                        .and_then(|value| parse_hex_bytes(value))
                        .ok_or_else(|| {
                            scenario_error(format!(
                                "cameraInitiatedTransfer '{}' needs a valid {kind} value",
                                state.gatt
                            ))
                        })
                };
                let values = TransferTriggerValues {
                    baseline: first_value(&state.baseline_values, "baseline")?,
                    triggered: first_value(&state.trigger_values, "trigger")?,
                };
                if transfer_values.insert(uuid.clone(), values).is_some() {
                    return Err(scenario_error(format!("cameraInitiatedTransfer declares trigger characteristic '{uuid}' more than once")));
                }
            }
        }

        let catalog: BTreeSet<String> = gatt
            .values()
            .chain(transfer_values.keys())
            .cloned()
            .collect();
        let reads = file
            .reads
            .iter()
            .map(|(name, value)| {
                let what = format!("read '{name}'");
                Ok((
                    resolve_or_uuid(name)?,
                    value_bytes(&value.hex, &value.utf8, &what)?,
                ))
            })
            .collect::<Result<Vec<_>, ScenarioError>>()?;
        let pairing_key_gate = match &file.pairing_key_gate {
            None => None,
            Some(gate) => {
                let key_uuid = resolve_or_uuid(&gate.gatt)?;
                let expected_key =
                    value_bytes(&gate.key.hex, &gate.key.utf8, "pairingKeyGate.key")?;
                if expected_key.is_empty() {
                    return Err(scenario_error("pairingKeyGate.key must not be empty"));
                }
                let ungated = gate
                    .ungated
                    .iter()
                    .map(|name| resolve_or_uuid(name))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut locked_att_errors = BTreeMap::new();
                for (name, &code) in &gate.locked_att_errors {
                    let uuid = resolve_or_uuid(name)?;
                    if locked_att_errors.insert(uuid.clone(), code).is_some() {
                        return Err(scenario_error(format!(
                            "pairingKeyGate.lockedAttErrors declares '{uuid}' more than once"
                        )));
                    }
                }
                Some(ScriptedPairingKeyGate {
                    key_uuid,
                    expected_key,
                    ungated,
                    locked_att_errors,
                })
            }
        };
        let (ap_client_wait, ap_client_wait_timeout) = match &file.ap_client_wait {
            None => (None, None),
            Some(wait) => {
                if wait.timeout_ms == 0 {
                    return Err(scenario_error(
                        "apClientWait.timeoutMs must be greater than 0",
                    ));
                }
                let launch_uuid = resolve_or_uuid(&wait.launch)?;
                let ap_state_uuid = resolve_or_uuid(&wait.ap_state)?;
                let launch_value = match &wait.launch_value {
                    Some(value) => {
                        let bytes =
                            value_bytes(&value.hex, &value.utf8, "apClientWait.launchValue")?;
                        if bytes.is_empty() {
                            return Err(scenario_error(
                                "apClientWait.launchValue must not be empty",
                            ));
                        }
                        Some(bytes)
                    }
                    None => None,
                };
                let launched_value = match &wait.launched {
                    Some(value) => {
                        let bytes = value_bytes(&value.hex, &value.utf8, "apClientWait.launched")?;
                        if bytes.is_empty() {
                            return Err(scenario_error("apClientWait.launched must not be empty"));
                        }
                        bytes
                    }
                    None => vec![0x01, 0x00],
                };
                let expired_value = match &wait.expired {
                    Some(value) => {
                        let bytes = value_bytes(&value.hex, &value.utf8, "apClientWait.expired")?;
                        if bytes.is_empty() {
                            return Err(scenario_error("apClientWait.expired must not be empty"));
                        }
                        bytes
                    }
                    None => vec![0x00, 0x00],
                };
                (
                    Some(ScriptedApClientWait {
                        launch_uuid,
                        launch_value,
                        ap_state_uuid,
                        launched_value,
                        expired_value,
                    }),
                    Some(Duration::from_millis(wait.timeout_ms)),
                )
            }
        };
        let mut notifications = Vec::new();
        let mut repeated_notifications = Vec::new();
        for entry in &file.notifications {
            let what = format!("notification on '{}'", entry.gatt);
            let payload = value_bytes(&entry.hex, &entry.utf8, &what)?;
            let uuid = resolve(&entry.gatt)?;
            if let Some(write) = &entry.after_each_fenced_write {
                if entry.after_fenced_write.is_some() {
                    return Err(scenario_error(format!(
                        "{what} cannot combine afterFencedWrite and afterEachFencedWrite"
                    )));
                }
                repeated_notifications.push(RepeatedNotification {
                    write_uuid: resolve(write)?,
                    notify_uuid: uuid,
                    payload,
                });
                continue;
            }
            let after_fenced_write = match &entry.after_fenced_write {
                Some(fence) => Some((resolve(&fence.gatt)?, fence.ordinal)),
                None => None,
            };
            notifications.push(ScriptedNotification {
                uuid,
                after_fenced_write,
                payload,
            });
        }
        let peer_disconnects = file
            .peer_disconnects
            .iter()
            .map(|entry| match (&entry.after_read, entry.await_disconnect) {
                (Some(name), false) => resolve(name).map(PeerDisconnectTrigger::AfterRead),
                (None, true) => Ok(PeerDisconnectTrigger::AwaitDisconnect),
                _ => Err(scenario_error(
                    "a peer disconnect needs exactly one of afterRead or awaitDisconnect: true",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (arm, device_name) = match &file.arming {
            None => (None, None),
            Some(arming) => {
                let arm = match (&arming.prep, &arming.launch) {
                    (Some(prep), Some(launch)) => Some((resolve(prep)?, resolve(launch)?)),
                    (None, None) => None,
                    _ => {
                        return Err(scenario_error(
                            "arming needs both prep and launch, or neither",
                        ))
                    }
                };
                let device_name = arming.device_name.as_deref().map(resolve).transpose()?;
                (arm, device_name)
            }
        };
        let mut advert_stages = BTreeMap::new();
        let peripherals = file
            .peripherals
            .iter()
            .map(|peripheral| {
                let id = canonical_uuid(&peripheral.id).ok_or_else(|| {
                    scenario_error(format!("peripheral id '{}' is not a UUID", peripheral.id))
                })?;
                if !peripheral.advert_after_peer_disconnects.is_empty() {
                    let stages = peripheral
                        .advert_after_peer_disconnects
                        .iter()
                        .map(|(&count, advert)| {
                            if !(1..=peer_disconnects.len()).contains(&count) {
                                return Err(scenario_error(format!(
                                    "peripheral '{id}': no peer-disconnect stage {count}"
                                )));
                            }
                            Ok((count, advert.decode(&id)?))
                        })
                        .collect::<Result<BTreeMap<_, _>, ScenarioError>>()?;
                    advert_stages.insert(id.clone(), stages);
                }
                let advert = peripheral.advert.decode(&id)?;
                Ok(SimulatedPeripheral { id, advert })
            })
            .collect::<Result<Vec<_>, ScenarioError>>()?;

        let mtu = file.mtu;
        let served_name = file.peripheral_name.clone();
        let session_link = link.clone();
        let factory = move || {
            let mut responder = BleResponder::new(catalog.iter().cloned()).with_mtu_cap(mtu);
            if let Some(name) = &served_name {
                responder = responder.with_peripheral_name(name);
            }
            for (uuid, bytes) in &reads {
                responder = responder.serve_read(uuid, bytes);
            }
            for entry in &notifications {
                responder = match &entry.after_fenced_write {
                    Some((write_uuid, ordinal)) => responder.queue_notification_after_fenced_write(
                        &entry.uuid,
                        write_uuid,
                        *ordinal,
                        &entry.payload,
                    ),
                    None => responder.queue_notification(&entry.uuid, &entry.payload),
                };
            }
            if let Some((prep, launch)) = &arm {
                responder = responder.link_arming(link.clone(), prep, launch);
            }
            if let Some(name_uuid) = &device_name {
                responder = responder.link_device_name(link.clone(), name_uuid);
            }
            if let Some(gate) = &pairing_key_gate {
                responder = responder.with_pairing_key_gate(&gate.key_uuid, &gate.expected_key);
                for uuid in &gate.ungated {
                    responder = responder.with_ungated_characteristic(uuid);
                }
                for (uuid, &code) in &gate.locked_att_errors {
                    responder = responder.with_locked_att_error(uuid, code);
                }
            }
            if let Some(wait) = &ap_client_wait {
                responder = responder.with_ap_client_wait(
                    &wait.launch_uuid,
                    wait.launch_value.as_deref(),
                    &wait.ap_state_uuid,
                    &wait.launched_value,
                    &wait.expired_value,
                );
            }
            responder
        };
        let mut scenario = BleScenario::new(peripherals, mtu, file.peripheral_name, factory);
        scenario.advert_stages = advert_stages;
        scenario.transfer_values = transfer_values;
        scenario.repeated_notifications = repeated_notifications;
        scenario.peer_disconnects = peer_disconnects;
        scenario.ap_client_wait_timeout = ap_client_wait_timeout;
        scenario.link = Some(session_link);
        Ok(scenario)
    }

    pub fn peripherals(&self) -> &[SimulatedPeripheral] {
        &self.peripherals
    }

    pub fn mtu(&self) -> u16 {
        self.mtu
    }
}

fn value_bytes(
    hex: &Option<String>,
    utf8: &Option<String>,
    what: &str,
) -> Result<Vec<u8>, ScenarioError> {
    match (hex, utf8) {
        (Some(hex), None) => {
            decode_hex(hex).ok_or_else(|| scenario_error(format!("{what}: invalid hex")))
        }
        (None, Some(text)) => Ok(text.as_bytes().to_vec()),
        _ => Err(scenario_error(format!(
            "{what} needs exactly one of hex or utf8"
        ))),
    }
}

/// Uppercase 8-4-4-4-12 hex form, or `None` when `text` is not a UUID.
fn canonical_uuid(text: &str) -> Option<String> {
    let groups: Vec<&str> = text.split('-').collect();
    let shaped = groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.chars().all(|c| c.is_ascii_hexdigit()));
    shaped.then(|| text.to_ascii_uppercase())
}

/// Pairs of hex digits only: no sign, prefix or separator.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The service-side BLE socket: one scenario, at most one connected client,
/// and the history of every finished responder's log. Cloning shares state.
#[derive(Clone)]
pub struct BleSocket {
    inner: Arc<Inner>,
}

struct Inner {
    scenario: BleScenario,
    transfer_active: watch::Sender<bool>,
    busy: AtomicBool,
    released: Notify,
    /// The connected client's responder. Locked only for synchronous
    /// responder calls, never across an await. Lock order: `active`, then
    /// `history`.
    active: Mutex<Option<BleResponder>>,
    history: Mutex<Vec<BleEvent>>,
    /// Who holds the slot and since when, for the `busy` log line.
    holder: Mutex<Option<(String, Instant)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds the single-client slot. Dropping it moves the responder's log into
/// the history and frees the slot, including when the connection task is
/// aborted at shutdown.
struct ActiveClient {
    inner: Arc<Inner>,
}

impl Drop for ActiveClient {
    fn drop(&mut self) {
        {
            let mut active = lock(&self.inner.active);
            if let Some(responder) = active.take() {
                lock(&self.inner.history).extend_from_slice(responder.log());
            }
        }
        *lock(&self.inner.holder) = None;
        self.inner.busy.store(false, Ordering::SeqCst);
        self.inner.released.notify_waiters();
    }
}

#[derive(Default)]
struct Connection {
    /// Subscribed characteristics in subscription order.
    subscribed: Vec<String>,
    peripheral: Option<String>,
    next_peer_disconnect: usize,
    ap_wait_generation: u64,
    ap_wait_deadline: Option<Instant>,
}

impl Connection {
    fn clear_ap_wait(&mut self) {
        self.ap_wait_generation = 0;
        self.ap_wait_deadline = None;
    }
}

struct WireError {
    code: &'static str,
    detail: String,
}

fn wire_error(code: &'static str, detail: impl Into<String>) -> WireError {
    WireError {
        code,
        detail: detail.into(),
    }
}

impl From<BleError> for WireError {
    fn from(error: BleError) -> Self {
        match &error {
            BleError::NotConnected => wire_error("not_connected", ""),
            BleError::ServicesNotDiscovered => wire_error("services_not_discovered", ""),
            BleError::NotExposed(uuid) => wire_error("not_exposed", uuid.clone()),
            BleError::PeerDisconnected => wire_error("peer_disconnected", ""),
            BleError::AttError { .. } => wire_error("att_error", error.to_string()),
            BleError::UnexpectedWrite { .. } | BleError::ScriptOutOfOrder { .. } => {
                wire_error("script_violation", error.to_string())
            }
            BleError::NoPeripheralName
            | BleError::MtuRequestFailed
            | BleError::PeerDisconnectNotObserved => {
                wire_error("script_violation", error.to_string())
            }
        }
    }
}

fn failure(id: Value, error: &WireError) -> Value {
    json!({"id": id, "ok": false, "error": {"code": error.code, "detail": error.detail}})
}

fn uuid_arg(request: &Value, name: &str) -> Result<String, WireError> {
    request
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase)
        .ok_or_else(|| wire_error("bad_request", format!("missing string argument '{name}'")))
}

fn bytes_arg(request: &Value, name: &str) -> Result<Vec<u8>, WireError> {
    let text = request
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| wire_error("bad_request", format!("missing hex argument '{name}'")))?;
    decode_hex(text).ok_or_else(|| wire_error("bad_request", format!("'{name}' is not hex")))
}

/// What the request loop does after sending a request's messages.
enum After {
    Continue,
    Close,
}

impl BleSocket {
    pub fn new(scenario: BleScenario) -> Self {
        BleSocket {
            inner: Arc::new(Inner {
                scenario,
                transfer_active: watch::Sender::new(false),
                busy: AtomicBool::new(false),
                released: Notify::new(),
                active: Mutex::new(None),
                history: Mutex::new(Vec::new()),
                holder: Mutex::new(None),
            }),
        }
    }

    pub fn scenario(&self) -> &BleScenario {
        &self.inner.scenario
    }

    pub(crate) fn set_transfer_active(&self, active: bool) {
        self.inner.transfer_active.send_if_modified(|current| {
            if *current == active {
                return false;
            }
            *current = active;
            true
        });
    }

    /// Every finished connection's responder log in order, then the connected
    /// client's log so far, as one consistent snapshot.
    pub fn log(&self) -> Vec<BleEvent> {
        let active = lock(&self.inner.active);
        let mut log = lock(&self.inner.history).clone();
        if let Some(responder) = active.as_ref() {
            log.extend_from_slice(responder.log());
        }
        log
    }

    /// Take the single-client slot, waiting up to [`BUSY_GRACE`] for an
    /// earlier connection to finish. A new session gets an unspent responder
    /// script, and an earlier session's prep write no longer counts. The
    /// armed state and the registered device name carry over.
    async fn claim(&self, peer: &str) -> Option<ActiveClient> {
        let deadline = Instant::now() + BUSY_GRACE;
        loop {
            let released = self.inner.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self
                .inner
                .busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                self.reset_responder(0);
                *lock(&self.inner.holder) = Some((peer.to_string(), Instant::now()));
                return Some(ActiveClient {
                    inner: self.inner.clone(),
                });
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return None;
            }
        }
    }

    /// Serve one client connection until it closes. `peer` labels the
    /// connection in the log.
    pub async fn serve<S>(&self, stream: S, peer: &str) -> std::io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (read, mut write) = tokio::io::split(stream);
        let mut reader = BufReader::new(read);
        let Some(_client) = self.claim(peer).await else {
            let holder = lock(&self.inner.holder).clone();
            let (holder_peer, held_ms) = holder.map_or((String::new(), 0), |(peer, since)| {
                (peer, since.elapsed().as_millis())
            });
            tracing::warn!(target: "ble", %peer, holder = %holder_peer, held_ms, "refused a concurrent client: busy");
            send(&mut write, &[json!({"event": "error", "code": "busy"})]).await?;
            return write.shutdown().await;
        };
        tracing::info!(target: "ble", %peer, "client connected; prep flag cleared, responder built from the scenario");
        let hello = json!({"event": "hello", "protocol": PROTOCOL, "version": PROTOCOL_VERSION});
        send(&mut write, &[hello]).await?;

        let mut connection = Connection::default();
        let mut transfer_active = self.inner.transfer_active.subscribe();
        let mut line = Vec::new();
        loop {
            // A control event can interrupt read_until after it has buffered
            // part of a request. Keep those bytes and their limit on resume.
            let mut bounded = (&mut reader).take((MAX_LINE_BYTES + 1 - line.len()) as u64);
            let read = tokio::select! {
                result = bounded.read_until(b'\n', &mut line) => result?,
                Ok(()) = transfer_active.changed(), if !self.inner.scenario.transfer_values.is_empty() => {
                    let active = *transfer_active.borrow_and_update();
                    let notifications = self.transfer_notifications(&connection, active);
                    send(&mut write, &notifications).await?;
                    continue;
                }
                () = async {
                    if let Some(deadline) = connection.ap_wait_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if connection.ap_wait_deadline.is_some() => {
                    connection.ap_wait_deadline = None;
                    let notifications = self.expire_ap_wait_notifications(&connection);
                    if !notifications.is_empty() {
                        send(&mut write, &notifications).await?;
                    }
                    continue;
                }
            };
            if read == 0 && line.is_empty() {
                break;
            }
            if line.len() > MAX_LINE_BYTES {
                let error = wire_error("bad_request", "request line too long");
                send(&mut write, &[failure(Value::Null, &error)]).await?;
                write.shutdown().await?;
                break;
            }
            let (messages, after) = self.handle(&mut connection, &line);
            line.clear();
            send(&mut write, &messages).await?;
            if let After::Close = after {
                write.shutdown().await?;
                break;
            }
        }
        tracing::info!(target: "ble", %peer, "client disconnected");
        Ok(())
    }

    /// One request: its response, then the events it made eligible.
    fn handle(&self, connection: &mut Connection, line: &[u8]) -> (Vec<Value>, After) {
        let request: Value = match serde_json::from_slice(line) {
            Ok(request) => request,
            Err(error) => {
                let error = wire_error("bad_request", format!("invalid JSON: {error}"));
                return (vec![failure(Value::Null, &error)], After::Continue);
            }
        };
        let Some(id) = request.get("id").and_then(Value::as_u64) else {
            let error = wire_error("bad_request", "id must be a non-negative integer");
            return (vec![failure(Value::Null, &error)], After::Continue);
        };
        let op = request.get("op").and_then(Value::as_str).unwrap_or("");
        let mut events = Vec::new();
        let mut after = After::Continue;
        let response = match self.dispatch(connection, op, &request, &mut events, &mut after) {
            Ok(mut result) => {
                self.sync_ap_wait_deadline(connection);
                let logged = Value::Object(result.clone());
                tracing::info!(target: "ble", id, op, request = %request, result = %logged, "ok");
                result.insert("id".into(), id.into());
                result.insert("ok".into(), true.into());
                Value::Object(result)
            }
            Err(error) => {
                tracing::info!(target: "ble", id, op, request = %request, code = error.code, detail = %error.detail, "error");
                if error.code == "peer_disconnected" {
                    if let Some(peripheral) = connection.peripheral.take() {
                        events.push(json!({"event": "disconnected", "peripheral": peripheral}));
                        connection.subscribed.clear();
                        connection.clear_ap_wait();
                        self.reset_responder(connection.next_peer_disconnect);
                    }
                }
                events.extend(self.drain_notifications(connection, None));
                failure(id.into(), &error)
            }
        };
        let mut messages = vec![response];
        messages.extend(events);
        (messages, after)
    }

    fn with_responder<T>(
        &self,
        call: impl FnOnce(&mut BleResponder) -> Result<T, BleError>,
    ) -> Result<T, WireError> {
        let mut active = lock(&self.inner.active);
        let responder = active
            .as_mut()
            .ok_or_else(|| wire_error("not_connected", "no responder for this connection"))?;
        call(responder).map_err(WireError::from)
    }

    fn reset_responder(&self, next_peer_disconnect: usize) {
        let scenario = &self.inner.scenario;
        if let Some(link) = &scenario.link {
            link.clear_prep_write();
        }
        let mut responder = (scenario.factory)();
        if next_peer_disconnect < scenario.peer_disconnects.len() {
            responder = responder.queue_peer_disconnect();
        }
        let mut active = lock(&self.inner.active);
        if let Some(previous) = active.replace(responder) {
            lock(&self.inner.history).extend_from_slice(previous.log());
        }
    }

    fn next_peer_disconnect(&self, connection: &Connection) -> Option<&PeerDisconnectTrigger> {
        self.inner
            .scenario
            .peer_disconnects
            .get(connection.next_peer_disconnect)
    }

    fn peer_disconnect(
        &self,
        connection: &mut Connection,
        events: &mut Vec<Value>,
    ) -> Result<(), WireError> {
        let peripheral = connection
            .peripheral
            .as_ref()
            .ok_or_else(|| WireError::from(BleError::NotConnected))?;
        self.with_responder(BleResponder::await_disconnect)?;
        events.push(json!({"event": "disconnected", "peripheral": peripheral}));
        connection.peripheral = None;
        connection.subscribed.clear();
        connection.clear_ap_wait();
        connection.next_peer_disconnect += 1;
        self.reset_responder(connection.next_peer_disconnect);
        Ok(())
    }

    fn dispatch(
        &self,
        connection: &mut Connection,
        op: &str,
        request: &Value,
        events: &mut Vec<Value>,
        after: &mut After,
    ) -> Result<Map<String, Value>, WireError> {
        let mut result = Map::new();
        let mut fenced_write = None;
        match op {
            "scan_start" => {
                for peripheral in &self.inner.scenario.peripherals {
                    let advert = self
                        .inner
                        .scenario
                        .advert_stages
                        .get(&peripheral.id)
                        .and_then(|stages| stages.get(&connection.next_peer_disconnect))
                        .unwrap_or(&peripheral.advert);
                    events.push(json!({
                        "event": "advert",
                        "peripheral": peripheral.id,
                        "service_uuids": advert.service_uuids,
                        "manufacturer_data": encode_hex(&advert.manufacturer_data),
                        "local_name": advert.local_name,
                        "service_data": {},
                        "tx_power": null,
                    }));
                }
            }
            "scan_stop" => {}
            "connect" => {
                let id = uuid_arg(request, "peripheral")?;
                if !self.inner.scenario.peripherals.iter().any(|p| p.id == id) {
                    return Err(wire_error("unknown_peripheral", id));
                }
                // A client reuses its link, so a repeated connect to the
                // connected peripheral leaves discovery and subscriptions
                // intact. The responder is reset after a peer disconnect.
                if connection.peripheral.as_deref() != Some(id.as_str()) {
                    self.with_responder(|responder| {
                        responder.connect();
                        Ok(())
                    })?;
                    connection.subscribed.clear();
                    connection.peripheral = Some(id);
                }
                result.insert("mtu".into(), self.inner.scenario.mtu.into());
                result.insert(
                    "peripheral_name".into(),
                    self.inner.scenario.peripheral_name.clone().into(),
                );
            }
            "discover" => {
                let characteristics = self.with_responder(|responder| {
                    responder.discover_services()?;
                    Ok(responder
                        .characteristics()
                        .map(String::from)
                        .collect::<Vec<_>>())
                })?;
                result.insert("characteristics".into(), characteristics.into());
            }
            "read" => {
                let uuid = uuid_arg(request, "uuid")?;
                let value = self.with_responder(|responder| {
                    if let Some(values) = self.inner.scenario.transfer_values.get(&uuid) {
                        let active = *self.inner.transfer_active.borrow();
                        responder.set_read_value(&uuid, values.current(active));
                    }
                    responder.read(&uuid)
                })?;
                result.insert("value".into(), encode_hex(&value).into());
                if matches!(self.next_peer_disconnect(connection), Some(PeerDisconnectTrigger::AfterRead(gatt)) if gatt == &uuid)
                {
                    self.peer_disconnect(connection, events)?;
                }
            }
            "write" => {
                let uuid = uuid_arg(request, "uuid")?;
                let value = bytes_arg(request, "value")?;
                self.with_responder(|responder| responder.write(&uuid, &value))?;
            }
            "write_fenced" => {
                let uuid = uuid_arg(request, "uuid")?;
                let value = bytes_arg(request, "value")?;
                let notify_uuid = uuid_arg(request, "notify_uuid")?;
                let subscribed = &connection.subscribed;
                self.with_responder(|responder| {
                    responder.write_with_notification_fence(&uuid, &value, &notify_uuid)?;
                    // A GATT server sends notifications only while the client
                    // has them enabled, so whatever this write released on an
                    // unsubscribed characteristic is never delivered.
                    let unsubscribed: Vec<String> = responder
                        .characteristics()
                        .filter(|candidate| !subscribed.iter().any(|s| s == candidate))
                        .map(String::from)
                        .collect();
                    for candidate in &unsubscribed {
                        responder.discard_released_notifications(candidate);
                    }
                    Ok(())
                })?;
                fenced_write = Some(uuid);
            }
            "subscribe" => {
                let uuid = uuid_arg(request, "uuid")?;
                self.with_responder(|responder| responder.subscribe(&uuid, CccdMode::Notify))?;
                if !connection.subscribed.contains(&uuid) {
                    connection.subscribed.push(uuid);
                }
            }
            "await_disconnect" => {
                if connection.peripheral.is_none() {
                    return Err(BleError::NotConnected.into());
                }
                if !matches!(
                    self.next_peer_disconnect(connection),
                    Some(PeerDisconnectTrigger::AwaitDisconnect)
                ) {
                    return Err(BleError::PeerDisconnectNotObserved.into());
                }
                self.peer_disconnect(connection, events)?;
            }
            "disconnect" => {
                connection.subscribed.clear();
                connection.peripheral = None;
                connection.clear_ap_wait();
                *after = After::Close;
            }
            other => return Err(wire_error("bad_request", format!("unknown op '{other}'"))),
        }
        events.extend(self.drain_notifications(connection, fenced_write.as_deref()));
        Ok(result)
    }

    fn sync_ap_wait_deadline(&self, connection: &mut Connection) {
        let Some(timeout) = self.inner.scenario.ap_client_wait_timeout else {
            return;
        };
        let active = lock(&self.inner.active);
        let Some(responder) = active.as_ref() else {
            return;
        };
        let generation = responder.ap_wait_generation();
        if generation > connection.ap_wait_generation {
            connection.ap_wait_generation = generation;
            connection.ap_wait_deadline = Some(Instant::now() + timeout);
        }
    }

    fn expire_ap_wait_notifications(&self, connection: &Connection) -> Vec<Value> {
        let expired = {
            let mut active = lock(&self.inner.active);
            active.as_mut().is_some_and(BleResponder::expire_ap_wait)
        };
        if expired {
            self.drain_notifications(connection, None)
        } else {
            Vec::new()
        }
    }

    fn transfer_notifications(&self, connection: &Connection, active: bool) -> Vec<Value> {
        connection
            .subscribed
            .iter()
            .filter_map(|uuid| {
                let values = self.inner.scenario.transfer_values.get(uuid)?;
                Some(notification(uuid, values.current(active)))
            })
            .collect()
    }

    /// Every eligible notification on the subscribed characteristics: per
    /// characteristic in queue order, across characteristics in subscription
    /// order. The responder keeps one queue per characteristic, so it holds
    /// no order across characteristics.
    fn drain_notifications(
        &self,
        connection: &Connection,
        fenced_write: Option<&str>,
    ) -> Vec<Value> {
        let mut events = Vec::new();
        let mut active = lock(&self.inner.active);
        let Some(responder) = active.as_mut() else {
            return events;
        };
        for uuid in &connection.subscribed {
            while let Some(payload) = responder.take_notification(uuid) {
                events.push(notification(uuid, &payload));
            }
            // The repeat rule survives the request. Its events belong only to
            // the subscribers present at this successful write's fence.
            if let Some(write) = fenced_write {
                for rule in &self.inner.scenario.repeated_notifications {
                    if rule.write_uuid == write && rule.notify_uuid == *uuid {
                        events.push(notification(uuid, &rule.payload));
                    }
                }
            }
        }
        events
    }
}

fn notification(uuid: &str, payload: &[u8]) -> Value {
    let value = encode_hex(payload);
    tracing::info!(target: "ble", %uuid, %value, "notification");
    json!({"event": "notification", "uuid": uuid, "value": value})
}

async fn send<W: AsyncWrite + Unpin>(write: &mut W, messages: &[Value]) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    for message in messages {
        serde_json::to_writer(&mut bytes, message)?;
        bytes.push(b'\n');
    }
    write.write_all(&bytes).await?;
    write.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_are_canonicalized_and_validated() {
        assert_eq!(
            canonical_uuid("0000fff1-0000-1000-8000-00805f9b34fb").as_deref(),
            Some("0000FFF1-0000-1000-8000-00805F9B34FB")
        );
        assert_eq!(canonical_uuid("FFF1"), None);
        assert_eq!(canonical_uuid("0000FFF1-0000-1000-8000-00805F9B34FG"), None);
    }

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        assert_eq!(decode_hex("0a0B"), Some(vec![0x0a, 0x0b]));
        assert_eq!(encode_hex(&[0x0a, 0x0b]), "0a0b");
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
        assert_eq!(decode_hex("+1"), None);
        assert_eq!(decode_hex("-1"), None);
        assert_eq!(decode_hex(""), Some(Vec::new()));
    }

    #[test]
    fn script_errors_map_to_script_violation_with_text() {
        let error = WireError::from(BleError::ScriptOutOfOrder {
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(error.code, "script_violation");
        assert!(error.detail.contains("expected a"));
    }
}
