//! In-memory BLE GATT responder + reference establishment walker (issue #25
//! Phase 1). The simulator side of the BLE pair flow: the responder plays the
//! camera (advert constants, GATT catalog, per-characteristic read/notify
//! policy from manifest data + test scripting), the walker plays the app
//! dispatcher, executing a manifest establishment plan against it. No real
//! radio — Phase 2 (BlueZ) would implement the same surface over a stack.
//!
//! Like the PTP/IP [`crate::Engine`], this is generic: vendor behavior comes
//! from manifest data and per-test policy, never from code branches. The
//! walker doubles as the executable reference for what a platform dispatcher
//! must do per verb (resolution semantics delegate to
//! `camera_config::index::eval`, the engine-owned spec).

use std::collections::{BTreeMap, BTreeSet};

use camera_config::index::eval;
use camera_config::index::types::AWAIT_REJECTION_REASON_KEY;
use camera_config::index::{
    AcquireSource, AwaitSource, BleAwaitUntilStep, BleNotifyUntil, BleWriteChunkStep, CccdMode,
    Encoding, NotifyCapture, PredicateOp, RetryFailureKind, Step, StepValue,
};
use protocol_primitives::{NikonConnectionConfiguration, NikonLssClient, NikonLssSession};

/// Reference-walker bound on a `bleAwaitUntil` loop: the deterministic
/// analogue of the dispatcher's wall-clock `timeout_ms`. A sticky-unsatisfied
/// source (a `serve_read` value that never meets `until`) hits this and fails
/// like a real timeout rather than spinning forever.
const MAX_AWAIT_ITERS: usize = 256;

/// One interaction the responder observed, in arrival order. Tests assert on
/// this log to prove a plan drove the camera in the expected reference app order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BleEvent {
    Connect,
    PeerDisconnect,
    RequestMtu { requested: u16, negotiated: u16 },
    DiscoverServices,
    Read { uuid: String },
    PeripheralName,
    NotificationFence { uuid: String },
    Write { uuid: String, value: Vec<u8> },
    Subscribe { uuid: String, mode: CccdMode },
}

#[derive(Debug, Clone)]
struct ScriptedNotification {
    payload: Vec<u8>,
    /// `None` means already buffered before the next fenced write. A tagged
    /// payload becomes eligible after the named write reaches that ordinal.
    after_fenced_write: Option<(String, u32)>,
    /// Dynamic connection-scoped notifications (such as AP-wait transitions)
    /// are cleared on connect and link drop; pre-scripted entries survive.
    clear_on_disconnect: bool,
}

/// One transport-neutral action in an exact GATT exchange script.
#[derive(Debug, Clone)]
enum ScriptedGattAction {
    ExactWrite { uuid: String, value: Vec<u8> },
    Indication { uuid: String, payload: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BleError {
    NotConnected,
    ServicesNotDiscovered,
    PeerDisconnectNotObserved,
    /// The characteristic isn't in this body's exposed catalog (or, for a
    /// read, has no value policy) — the in-memory analogue of a GATT
    /// attribute-not-found error.
    NotExposed(String),
    /// No peripheral name was scripted; the in-memory analogue of a host
    /// stack that cannot supply `CBPeripheral.name` for the bound peripheral.
    NoPeripheralName,
    /// The ATT MTU request itself failed (a GATT error or timeout), as
    /// distinct from negotiating below a manifest floor.
    MtuRequestFailed,
    /// The peripheral terminated the BLE link in response to an operation.
    PeerDisconnected,
    /// The peripheral replied with an ATT Error Response and kept the link open.
    AttError {
        uuid: String,
        code: u8,
    },
    /// An exact-write script was active and the next write did not match it.
    UnexpectedWrite {
        expected_uuid: String,
        expected_value: Vec<u8>,
        actual_uuid: String,
        actual_value: Vec<u8>,
    },
    ScriptOutOfOrder {
        expected: String,
        actual: String,
    },
}

impl std::fmt::Display for BleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BleError::NotConnected => write!(f, "peripheral not connected"),
            BleError::ServicesNotDiscovered => write!(f, "GATT services not discovered"),
            BleError::PeerDisconnectNotObserved => write!(f, "peer disconnect not observed"),
            BleError::NotExposed(uuid) => write!(f, "characteristic {uuid} not exposed"),
            BleError::NoPeripheralName => write!(f, "peripheral name not served"),
            BleError::MtuRequestFailed => write!(f, "MTU request failed"),
            BleError::PeerDisconnected => write!(f, "peer disconnected"),
            BleError::AttError { uuid, code } => {
                write!(f, "ATT error 0x{code:02x} on characteristic {uuid}")
            }
            BleError::UnexpectedWrite {
                expected_uuid,
                expected_value,
                actual_uuid,
                actual_value,
            } => write!(
                f,
                "unexpected write to {actual_uuid}: {actual_value:02x?}; expected {expected_uuid}: {expected_value:02x?}"
            ),
            BleError::ScriptOutOfOrder { expected, actual } => {
                write!(f, "scripted GATT action out of order: expected {expected}, got {actual}")
            }
        }
    }
}

/// Per-connection GATT access gate unlocked by writing `expected_key` to
/// `key_uuid`.
struct PairingKeyGate {
    key_uuid: String,
    expected_key: Vec<u8>,
    unlocked: bool,
}

/// Optional AP client-wait session triggered by a matching launch write.
struct ApClientWait {
    launch_uuid: String,
    launch_value: Option<Vec<u8>>,
    ap_state_uuid: String,
    launched_value: Vec<u8>,
    expired_value: Vec<u8>,
    active: bool,
    generation: u64,
}

/// Deterministic in-memory GATT peripheral. Construct from the manifest's
/// symbolic-name → UUID catalog, then script per-characteristic behavior:
/// [`serve_read`](Self::serve_read) values and
/// [`queue_notification`](Self::queue_notification) payloads.
///
/// A characteristic in the catalog accepts writes and CCCD subscriptions; a
/// read additionally needs a served value (a catalogued-but-unserved
/// characteristic read fails like a real body that doesn't expose it — the
/// LEGACY `deviceIdentificationNumber` case).
pub struct BleResponder {
    catalog: BTreeSet<String>,
    read_values: BTreeMap<String, Vec<u8>>,
    /// Per-read evolving values (for `bleAwaitUntil` read-poll loops): each
    /// read pops the next, the last value is sticky. Checked before
    /// `read_values`.
    read_sequences: BTreeMap<String, Vec<Vec<u8>>>,
    notify_queues: BTreeMap<String, Vec<ScriptedNotification>>,
    /// Global so scripts can assert ordering across characteristics. Empty
    /// preserves the responder's historical permissive-write behavior.
    gatt_script: Vec<ScriptedGattAction>,
    fenced_write_counts: BTreeMap<String, u32>,
    mtu_cap: u16,
    /// Script the MTU request itself failing (a GATT error or timeout), as
    /// distinct from negotiating below a manifest floor.
    mtu_request_fails: bool,
    /// The platform peripheral name a `blePeripheralName` step serves (§11.4b).
    /// Unset fails the step, like a catalogued-but-unserved read.
    peripheral_name: Option<String>,
    connected: bool,
    services_discovered: bool,
    peer_disconnect_pending: bool,
    log: Vec<BleEvent>,
    /// Cross-transport arming link (#102): a write to `arm_uuid`
    /// (`IMAGE_TRANSFER_SETTING`) notes the prep; a write to `launch_uuid`
    /// (function-launch) latches the linked engine armed to that prep flag.
    arming: Option<crate::link::SharedLink>,
    arm_uuid: Option<String>,
    launch_uuid: Option<String>,
    /// A write to `name_uuid` (`deviceNameString`) registers the host's device
    /// name on the linked engine (#109) — the init handshake gates on it.
    name_uuid: Option<String>,
    /// Active CCCD subscriptions on the current connection. Cleared on
    /// connect, peer disconnect, and gate-triggered link drops.
    subscriptions: BTreeMap<String, CccdMode>,
    /// Optional per-connection pairing-key gate: while locked, non-exempt
    /// GATT access drops the link or returns a configured ATT error.
    pairing_key_gate: Option<PairingKeyGate>,
    gate_ungated: BTreeSet<String>,
    gate_locked_att_errors: BTreeMap<String, u8>,
    /// Optional AP client-wait model triggered by a launch write.
    ap_client_wait: Option<ApClientWait>,
}

impl BleResponder {
    /// `catalog` is the manifest's `gatt:` map values (UUIDs). Names are not
    /// kept — steps arrive with UUIDs already resolved by the loader (§11.3).
    pub fn new<I: IntoIterator<Item = String>>(catalog: I) -> Self {
        BleResponder {
            catalog: catalog.into_iter().collect(),
            read_values: BTreeMap::new(),
            read_sequences: BTreeMap::new(),
            notify_queues: BTreeMap::new(),
            gatt_script: Vec::new(),
            fenced_write_counts: BTreeMap::new(),
            mtu_cap: 247,
            mtu_request_fails: false,
            peripheral_name: None,
            connected: false,
            services_discovered: false,
            peer_disconnect_pending: false,
            log: Vec::new(),
            arming: None,
            arm_uuid: None,
            launch_uuid: None,
            name_uuid: None,
            subscriptions: BTreeMap::new(),
            pairing_key_gate: None,
            gate_ungated: BTreeSet::new(),
            gate_locked_att_errors: BTreeMap::new(),
            ap_client_wait: None,
        }
    }

    /// Link this responder to an engine's arming state (#102): a write to
    /// `arm_uuid` (`IMAGE_TRANSFER_SETTING`) arms the AP handoff, and a write to
    /// `launch_uuid` (function-launch) latches the engine armed to it — so a plan
    /// that skips the prep write leaves the engine to drop `InitCommandRequest`.
    pub fn link_arming(
        mut self,
        link: crate::link::SharedLink,
        arm_uuid: &str,
        launch_uuid: &str,
    ) -> Self {
        self.catalog.insert(arm_uuid.to_string());
        self.catalog.insert(launch_uuid.to_string());
        self.arming = Some(link);
        self.arm_uuid = Some(arm_uuid.to_string());
        self.launch_uuid = Some(launch_uuid.to_string());
        self
    }

    /// Link this responder so a write to `name_uuid` (`deviceNameString`) registers
    /// the host's device name on the engine (#109): the init handshake then drops
    /// an `InitCommandRequest` whose friendly name disagrees. Shares the same
    /// `SharedLink` as [`Self::link_arming`] (cloned `Arc`), so both may be chained.
    pub fn link_device_name(mut self, link: crate::link::SharedLink, name_uuid: &str) -> Self {
        self.catalog.insert(name_uuid.to_string());
        self.arming = Some(link);
        self.name_uuid = Some(name_uuid.to_string());
        self
    }

    /// Serve `bytes` on every read of `uuid` (also adds it to the catalog).
    pub fn serve_read(mut self, uuid: &str, bytes: &[u8]) -> Self {
        self.set_read_value(uuid, bytes);
        self
    }

    /// Change a characteristic's fixed read value for the active responder.
    pub fn set_read_value(&mut self, uuid: &str, bytes: &[u8]) {
        self.catalog.insert(uuid.to_string());
        self.read_values.insert(uuid.to_string(), bytes.to_vec());
    }

    /// Serve an evolving sequence of read values on `uuid`: each `read` pops
    /// the next, the last value is sticky (returned on every read once the
    /// sequence is down to one). Drives `bleAwaitUntil` read-poll loops —
    /// e.g. `serve_read_sequence(color, [0, 0, 1])` models AF focusing then
    /// locking. Takes precedence over `serve_read` for the same uuid.
    pub fn serve_read_sequence(mut self, uuid: &str, values: Vec<Vec<u8>>) -> Self {
        self.catalog.insert(uuid.to_string());
        self.read_sequences.insert(uuid.to_string(), values);
        self
    }

    /// Buffer a notification payload immediately. A later fenced write for
    /// this characteristic discards it as pre-command state.
    pub fn queue_notification(mut self, uuid: &str, payload: &[u8]) -> Self {
        self.catalog.insert(uuid.to_string());
        self.notify_queues
            .entry(uuid.to_string())
            .or_default()
            .push(ScriptedNotification {
                payload: payload.to_vec(),
                after_fenced_write: None,
                clear_on_disconnect: false,
            });
        self
    }

    /// Script a notification caused by the `ordinal`th fenced write to
    /// `write_uuid`. It is not buffered until that write occurs, which lets the
    /// deterministic oracle distinguish stale queue entries from causal ones.
    pub fn queue_notification_after_fenced_write(
        mut self,
        uuid: &str,
        write_uuid: &str,
        ordinal: u32,
        payload: &[u8],
    ) -> Self {
        self.catalog.insert(uuid.to_string());
        self.catalog.insert(write_uuid.to_string());
        self.notify_queues
            .entry(uuid.to_string())
            .or_default()
            .push(ScriptedNotification {
                payload: payload.to_vec(),
                after_fenced_write: Some((write_uuid.to_string(), ordinal)),
                clear_on_disconnect: false,
            });
        self
    }

    /// Require the next scripted action to be this exact write. The global
    /// action order makes this useful for any finite multi-characteristic
    /// exchange without teaching the responder a vendor protocol.
    pub fn expect_exact_write(mut self, uuid: &str, value: &[u8]) -> Self {
        self.catalog.insert(uuid.to_string());
        self.gatt_script.push(ScriptedGattAction::ExactWrite {
            uuid: uuid.to_string(),
            value: value.to_vec(),
        });
        self
    }

    /// Queue an indication as the next scripted action. It becomes available
    /// only after every earlier exact write/indication has been consumed.
    pub fn queue_ordered_indication(mut self, uuid: &str, payload: &[u8]) -> Self {
        self.catalog.insert(uuid.to_string());
        self.gatt_script.push(ScriptedGattAction::Indication {
            uuid: uuid.to_string(),
            payload: payload.to_vec(),
        });
        self
    }

    /// Cap the negotiable ATT MTU (default 247, typical BLE 5 stack).
    pub fn with_mtu_cap(mut self, cap: u16) -> Self {
        self.mtu_cap = cap;
        self
    }

    /// Script the MTU request itself failing, like a GATT error or timeout on
    /// a request-API platform (#449).
    pub fn with_failing_mtu_request(mut self) -> Self {
        self.mtu_request_fails = true;
        self
    }

    /// Serve a platform peripheral name to `blePeripheralName` steps (§11.4b).
    pub fn with_peripheral_name(mut self, name: &str) -> Self {
        self.peripheral_name = Some(name.to_string());
        self
    }

    /// Gate GATT access per connection until `expected_key` is written to
    /// `key_uuid` (also adds `key_uuid` to the catalog). A wrong key write
    /// drops the link even after the gate is unlocked.
    pub fn with_pairing_key_gate(mut self, key_uuid: &str, expected_key: &[u8]) -> Self {
        self.catalog.insert(key_uuid.to_string());
        self.pairing_key_gate = Some(PairingKeyGate {
            key_uuid: key_uuid.to_string(),
            expected_key: expected_key.to_vec(),
            unlocked: false,
        });
        self
    }

    /// Exempt `uuid` from the pairing-key gate while locked. Does not add
    /// `uuid` to the catalog, so omitted characteristics still fail as
    /// unexposed.
    pub fn with_ungated_characteristic(mut self, uuid: &str) -> Self {
        self.gate_ungated.insert(uuid.to_string());
        self
    }

    /// Return an ATT error (keeping the link open) when `uuid` is accessed
    /// while the pairing-key gate is locked (also adds `uuid` to the catalog).
    pub fn with_locked_att_error(mut self, uuid: &str, code: u8) -> Self {
        self.catalog.insert(uuid.to_string());
        self.gate_locked_att_errors.insert(uuid.to_string(), code);
        self
    }

    /// Model an AP client-wait session triggered by a write to `launch_uuid`
    /// (matching `launch_value` when provided). When inactive, a matching write
    /// sets `ap_state_uuid` to `launched_value`, queues that payload when
    /// `ap_state_uuid` is subscribed, marks the wait active, and increments
    /// [`Self::ap_wait_generation`]. Additional matching writes while active do
    /// not re-emit or advance the generation. Calling [`Self::expire_ap_wait`]
    /// ends the session, restores `ap_state_uuid` to `expired_value`, and queues
    /// that payload when subscribed.
    pub fn with_ap_client_wait(
        mut self,
        launch_uuid: &str,
        launch_value: Option<&[u8]>,
        ap_state_uuid: &str,
        launched_value: &[u8],
        expired_value: &[u8],
    ) -> Self {
        self.catalog.insert(launch_uuid.to_string());
        self.catalog.insert(ap_state_uuid.to_string());
        self.read_values
            .entry(ap_state_uuid.to_string())
            .or_insert_with(|| expired_value.to_vec());
        self.ap_client_wait = Some(ApClientWait {
            launch_uuid: launch_uuid.to_string(),
            launch_value: launch_value.map(<[u8]>::to_vec),
            ap_state_uuid: ap_state_uuid.to_string(),
            launched_value: launched_value.to_vec(),
            expired_value: expired_value.to_vec(),
            active: false,
            generation: 0,
        });
        self
    }

    /// The platform peripheral-name lookup: host-side on stacks that hide the
    /// GAP service, never a GATT read. Unserved fails like an unserved read.
    pub fn peripheral_name(&mut self) -> Result<String, BleError> {
        if !self.connected {
            return Err(BleError::NotConnected);
        }
        self.log.push(BleEvent::PeripheralName);
        self.peripheral_name
            .clone()
            .ok_or(BleError::NoPeripheralName)
    }

    fn clear_connection_notifications(&mut self) {
        for queue in self.notify_queues.values_mut() {
            queue.retain(|entry| !entry.clear_on_disconnect);
        }
    }

    pub fn connect(&mut self) {
        self.connected = true;
        self.services_discovered = false;
        self.subscriptions.clear();
        self.clear_connection_notifications();
        if let Some(gate) = &mut self.pairing_key_gate {
            gate.unlocked = false;
        }
        self.log.push(BleEvent::Connect);
    }

    fn drop_link_by_peer(&mut self) {
        self.connected = false;
        self.services_discovered = false;
        self.subscriptions.clear();
        self.clear_connection_notifications();
        if let Some(gate) = &mut self.pairing_key_gate {
            gate.unlocked = false;
        }
        self.log.push(BleEvent::PeerDisconnect);
    }

    /// Script the camera dropping the active link (remote-boot lifecycle).
    pub fn queue_peer_disconnect(mut self) -> Self {
        self.peer_disconnect_pending = true;
        self
    }

    pub fn await_disconnect(&mut self) -> Result<(), BleError> {
        if !self.connected {
            return Err(BleError::NotConnected);
        }
        if !self.peer_disconnect_pending {
            return Err(BleError::PeerDisconnectNotObserved);
        }
        self.peer_disconnect_pending = false;
        self.drop_link_by_peer();
        Ok(())
    }

    pub fn request_mtu(&mut self, requested: u16) -> Result<u16, BleError> {
        if !self.connected {
            return Err(BleError::NotConnected);
        }
        if self.mtu_request_fails {
            return Err(BleError::MtuRequestFailed);
        }
        let negotiated = requested.min(self.mtu_cap);
        self.log.push(BleEvent::RequestMtu {
            requested,
            negotiated,
        });
        Ok(negotiated)
    }

    pub fn discover_services(&mut self) -> Result<(), BleError> {
        if !self.connected {
            return Err(BleError::NotConnected);
        }
        self.services_discovered = true;
        self.log.push(BleEvent::DiscoverServices);
        Ok(())
    }

    fn require_char(&self, uuid: &str) -> Result<(), BleError> {
        if !self.connected {
            return Err(BleError::NotConnected);
        }
        if !self.services_discovered {
            return Err(BleError::ServicesNotDiscovered);
        }
        if !self.catalog.contains(uuid) {
            return Err(BleError::NotExposed(uuid.to_string()));
        }
        Ok(())
    }

    fn enforce_locked_gate(&mut self, uuid: &str) -> Result<(), BleError> {
        if let Some(&code) = self.gate_locked_att_errors.get(uuid) {
            return Err(BleError::AttError {
                uuid: uuid.to_string(),
                code,
            });
        }
        if self.gate_ungated.contains(uuid) {
            return Ok(());
        }
        self.drop_link_by_peer();
        Err(BleError::PeerDisconnected)
    }

    fn enforce_non_key_write_gate(&mut self, uuid: &str) -> Result<(), BleError> {
        let locked = self
            .pairing_key_gate
            .as_ref()
            .is_some_and(|gate| !gate.unlocked);
        if locked {
            self.enforce_locked_gate(uuid)?;
        }
        Ok(())
    }

    fn enforce_write_gate(&mut self, uuid: &str, value: &[u8]) -> Result<(), BleError> {
        let Some(gate) = &mut self.pairing_key_gate else {
            return Ok(());
        };
        if uuid == gate.key_uuid {
            if value == gate.expected_key.as_slice() {
                gate.unlocked = true;
                return Ok(());
            }
            self.drop_link_by_peer();
            return Err(BleError::PeerDisconnected);
        }
        if !gate.unlocked {
            self.enforce_locked_gate(uuid)?;
        }
        Ok(())
    }

    pub fn read(&mut self, uuid: &str) -> Result<Vec<u8>, BleError> {
        self.require_char(uuid)?;
        self.enforce_non_key_write_gate(uuid)?;
        self.log.push(BleEvent::Read {
            uuid: uuid.to_string(),
        });
        // Sequenced reads (await loops) take precedence: advance while more
        // than one remains, stick on the last.
        if let Some(seq) = self.read_sequences.get_mut(uuid) {
            if seq.len() > 1 {
                return Ok(seq.remove(0));
            }
            if let Some(last) = seq.first() {
                return Ok(last.clone());
            }
        }
        self.read_values
            .get(uuid)
            .cloned()
            .ok_or_else(|| BleError::NotExposed(uuid.to_string()))
    }

    pub fn write(&mut self, uuid: &str, value: &[u8]) -> Result<(), BleError> {
        self.preflight_write(uuid, value)?;
        self.enforce_write_gate(uuid, value)?;
        self.commit_write(uuid, value);
        Ok(())
    }

    fn commit_write(&mut self, uuid: &str, value: &[u8]) {
        if matches!(
            self.gatt_script.first(),
            Some(ScriptedGattAction::ExactWrite { .. })
        ) {
            self.gatt_script.remove(0);
        }
        self.log.push(BleEvent::Write {
            uuid: uuid.to_string(),
            value: value.to_vec(),
        });
        // Cross-transport arming (#102): the prep write arms; function-launch
        // latches the linked engine armed to whether the prep write preceded it.
        // The deviceNameString write (#109) registers the host's name for the init
        // friendly-name consistency gate. The three UUIDs are distinct.
        if let Some(link) = &self.arming {
            if self.arm_uuid.as_deref() == Some(uuid) {
                link.note_prep_write();
            } else if self.launch_uuid.as_deref() == Some(uuid) {
                link.launch_ap();
            } else if self.name_uuid.as_deref() == Some(uuid) {
                if let Ok(name) = std::str::from_utf8(value) {
                    link.note_device_name(name.to_string());
                }
            }
        }
        let launched_ap = if let Some(ap_wait) = &mut self.ap_client_wait {
            let matches_launch = ap_wait.launch_uuid == uuid
                && ap_wait
                    .launch_value
                    .as_deref()
                    .is_none_or(|expected| expected == value);
            if matches_launch && !ap_wait.active {
                ap_wait.active = true;
                ap_wait.generation += 1;
                Some((
                    ap_wait.ap_state_uuid.clone(),
                    ap_wait.launched_value.clone(),
                ))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((ap_state_uuid, launched_value)) = launched_ap {
            self.read_sequences.remove(&ap_state_uuid);
            self.read_values
                .insert(ap_state_uuid.clone(), launched_value.clone());
            if self.is_subscribed(&ap_state_uuid) {
                self.notify_queues
                    .entry(ap_state_uuid)
                    .or_default()
                    .push(ScriptedNotification {
                        payload: launched_value,
                        after_fenced_write: None,
                        clear_on_disconnect: true,
                    });
            }
        }
    }

    fn preflight_write(&self, uuid: &str, value: &[u8]) -> Result<(), BleError> {
        self.require_char(uuid)?;
        match self.gatt_script.first() {
            Some(ScriptedGattAction::ExactWrite {
                uuid: expected_uuid,
                value: expected_value,
            }) if expected_uuid != uuid || expected_value != value => {
                Err(BleError::UnexpectedWrite {
                    expected_uuid: expected_uuid.clone(),
                    expected_value: expected_value.clone(),
                    actual_uuid: uuid.to_string(),
                    actual_value: value.to_vec(),
                })
            }
            Some(ScriptedGattAction::Indication {
                uuid: expected_uuid,
                ..
            }) => Err(BleError::ScriptOutOfOrder {
                expected: format!("indication from {expected_uuid}"),
                actual: format!("write to {uuid}"),
            }),
            _ => Ok(()),
        }
    }

    /// Atomically discard the notification characteristic's buffered prefix
    /// and issue the write. Scripted notifications caused by this write become
    /// eligible only after the write is recorded.
    pub fn write_with_notification_fence(
        &mut self,
        uuid: &str,
        value: &[u8],
        notification_uuid: &str,
    ) -> Result<(), BleError> {
        // Validate both characteristics and the pairing-key gate before
        // mutating the queue or ordinal. `commit_write` is infallible.
        self.preflight_write(uuid, value)?;
        self.require_char(notification_uuid)?;
        self.enforce_write_gate(uuid, value)?;
        let next_ordinal = self.fenced_write_counts.get(uuid).copied().unwrap_or(0) + 1;
        let fenced_write_counts = &self.fenced_write_counts;
        if let Some(queue) = self.notify_queues.get_mut(notification_uuid) {
            queue.retain(|entry| {
                entry
                    .after_fenced_write
                    .as_ref()
                    .is_some_and(|(write_uuid, ordinal)| {
                        !fenced_write_counts
                            .get(write_uuid)
                            .is_some_and(|count| count >= ordinal)
                    })
            });
        }
        self.log.push(BleEvent::NotificationFence {
            uuid: notification_uuid.to_string(),
        });
        self.fenced_write_counts
            .insert(uuid.to_string(), next_ordinal);
        self.commit_write(uuid, value);
        Ok(())
    }

    /// CCCD descriptor write — success IS the ack (§11.8 `bleSubscribe`).
    pub fn subscribe(&mut self, uuid: &str, mode: CccdMode) -> Result<(), BleError> {
        self.require_char(uuid)?;
        self.enforce_non_key_write_gate(uuid)?;
        self.subscriptions.insert(uuid.to_string(), mode);
        self.log.push(BleEvent::Subscribe {
            uuid: uuid.to_string(),
            mode,
        });
        Ok(())
    }

    /// Whether `uuid` currently has an active CCCD subscription on this link.
    pub fn is_subscribed(&self, uuid: &str) -> bool {
        self.connected && self.services_discovered && self.subscriptions.contains_key(uuid)
    }

    /// Monotonic counter incremented each time an AP client-wait session starts.
    pub fn ap_wait_generation(&self) -> u64 {
        self.ap_client_wait
            .as_ref()
            .map_or(0, |wait| wait.generation)
    }

    /// Whether an AP client-wait session is currently active.
    pub fn ap_wait_active(&self) -> bool {
        self.ap_client_wait.as_ref().is_some_and(|wait| wait.active)
    }

    /// End the active AP client-wait session, restoring the configured expired
    /// AP-state value and queuing an indication when subscribed. Returns `true`
    /// when an active session expired.
    pub fn expire_ap_wait(&mut self) -> bool {
        let expired = match &mut self.ap_client_wait {
            Some(ap_wait) if ap_wait.active => {
                ap_wait.active = false;
                Some((ap_wait.ap_state_uuid.clone(), ap_wait.expired_value.clone()))
            }
            _ => None,
        };
        let Some((ap_state_uuid, expired_value)) = expired else {
            return false;
        };
        self.read_sequences.remove(&ap_state_uuid);
        self.read_values
            .insert(ap_state_uuid.clone(), expired_value.clone());
        if self.is_subscribed(&ap_state_uuid) {
            self.notify_queues
                .entry(ap_state_uuid)
                .or_default()
                .push(ScriptedNotification {
                    payload: expired_value,
                    after_fenced_write: None,
                    clear_on_disconnect: true,
                });
        }
        true
    }

    /// Pop the next queued notification payload for `uuid`, if any.
    pub fn take_notification(&mut self, uuid: &str) -> Option<Vec<u8>> {
        if !self.is_subscribed(uuid) {
            return None;
        }
        if let Some(action) = self.gatt_script.first() {
            match action {
                ScriptedGattAction::Indication {
                    uuid: scripted_uuid,
                    ..
                } if scripted_uuid == uuid => {
                    let ScriptedGattAction::Indication { payload, .. } = self.gatt_script.remove(0)
                    else {
                        unreachable!("matched indication above")
                    };
                    return Some(payload);
                }
                _ => return None,
            }
        }
        let queue = self.notify_queues.get_mut(uuid)?;
        let eligible = match &queue.first()?.after_fenced_write {
            None => true,
            Some((write_uuid, ordinal)) => self
                .fenced_write_counts
                .get(write_uuid)
                .is_some_and(|count| count >= ordinal),
        };
        eligible.then(|| queue.remove(0).payload)
    }

    /// Drop the notifications on `uuid` that fenced writes have already
    /// released. Entries queued without a fenced-write cause, and entries
    /// still waiting for their write, are kept. A transport calls this for a
    /// characteristic whose notifications the client has not enabled, since a
    /// GATT server sends notifications only while they are enabled.
    pub fn discard_released_notifications(&mut self, uuid: &str) {
        let fenced_write_counts = &self.fenced_write_counts;
        if let Some(queue) = self.notify_queues.get_mut(uuid) {
            queue.retain(|entry| match &entry.after_fenced_write {
                None => true,
                Some((write_uuid, ordinal)) => !fenced_write_counts
                    .get(write_uuid)
                    .is_some_and(|count| count >= ordinal),
            });
        }
    }

    /// Every interaction, in order.
    pub fn log(&self) -> &[BleEvent] {
        &self.log
    }

    /// Convenience: the payloads written to `uuid`, in order.
    pub fn written(&self, uuid: &str) -> Vec<&[u8]> {
        self.log
            .iter()
            .filter_map(|e| match e {
                BleEvent::Write { uuid: u, value } if u == uuid => Some(value.as_slice()),
                _ => None,
            })
            .collect()
    }

    /// The exposed characteristic UUIDs in sorted order: what a transport
    /// adapter reports as the discovered GATT table.
    pub fn characteristics(&self) -> impl Iterator<Item = &str> {
        self.catalog.iter().map(String::as_str)
    }

    /// Convenience: the CCCD-subscribed UUIDs, in order.
    pub fn subscribed(&self) -> Vec<&str> {
        self.log
            .iter()
            .filter_map(|e| match e {
                BleEvent::Subscribe { uuid, .. } => Some(uuid.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Walk failure: which step (by verb + position) and why. Tolerant steps
/// never produce one — their failures are skipped like a real dispatcher.
#[derive(Debug)]
pub struct WalkError {
    pub step: String,
    pub kind: RetryFailureKind,
    pub message: String,
    pub context: BTreeMap<String, String>,
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.message)
    }
}

/// Whether a completed establishment walk observed its declared registration
/// confirmation signal (plan §11.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstablishmentConfirmOutcome {
    Satisfied,
    Unsatisfied,
    NotDeclared,
}

/// Per-walk confirmation verdict plus terminal tolerated-step reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EstablishmentWalkSummary {
    pub confirm_outcome: EstablishmentConfirmOutcome,
    pub tolerated_step_count: u32,
    pub tolerated_step_paths: Vec<String>,
}

/// Result of a completed walk: final scope, step count, and establishment
/// confirmation/tolerance summary.
pub struct WalkOutcome {
    pub scope: BTreeMap<String, String>,
    pub steps_run: usize,
    pub summary: EstablishmentWalkSummary,
}

struct WalkCtx<'a> {
    responder: &'a mut BleResponder,
    scope: BTreeMap<String, String>,
    /// Encoding each scope key was captured with — lets `{ captured: … }`
    /// writes re-encode integer captures (the RED `idNumber` u32) instead
    /// of guessing from the scope string.
    encodings: BTreeMap<String, Encoding>,
    runtime_params: BTreeMap<String, String>,
    subscriptions: BTreeSet<(String, bool)>,
    /// Opaque authenticated cipher state, never exposed through scope/logs.
    nikon_lss_session: Option<NikonLssSession>,
    steps_run: usize,
    confirm_outcome: EstablishmentConfirmOutcome,
    tolerated_step_paths: Vec<String>,
}

/// Execute an establishment plan against the responder — the reference
/// dispatcher. `retries`/`retryDelayMs` are honoured as semantics but not as
/// timing: the responder is deterministic, so a step either succeeds on the
/// first try or never (a retry loop would spin on the same answer). Regex
/// `until: matches` is unsupported here (the engine deliberately carries no
/// regex dependency); plans using it need a platform dispatcher.
///
/// `initial_encodings` carries the encoding each recognition-seeded capture
/// decoded with (`eval::advert_capture_encodings`), seeding `ctx.encodings`
/// just as in-walk `bleRead`/`bleNotify` captures do. Without it a later
/// `{ captured: … }` write-back of an advert capture falls back to the
/// scope-string heuristic, which silently hex-decodes an even-length all-hex
/// ASCII value instead of writing its bytes (#43).
pub fn walk_establishment(
    responder: &mut BleResponder,
    steps: &[Step],
    initial_scope: &BTreeMap<String, String>,
    initial_encodings: &BTreeMap<String, Encoding>,
    runtime_params: &BTreeMap<String, String>,
) -> Result<WalkOutcome, WalkError> {
    let confirm_outcome = if steps.iter().any(step_declares_confirmation) {
        EstablishmentConfirmOutcome::Unsatisfied
    } else {
        EstablishmentConfirmOutcome::NotDeclared
    };
    let mut ctx = WalkCtx {
        responder,
        scope: initial_scope.clone(),
        encodings: initial_encodings.clone(),
        runtime_params: runtime_params.clone(),
        subscriptions: BTreeSet::new(),
        nikon_lss_session: None,
        steps_run: 0,
        confirm_outcome,
        tolerated_step_paths: Vec::new(),
    };
    walk_steps(&mut ctx, steps, "steps")?;
    Ok(WalkOutcome {
        scope: ctx.scope,
        steps_run: ctx.steps_run,
        summary: EstablishmentWalkSummary {
            confirm_outcome: ctx.confirm_outcome,
            tolerated_step_count: ctx.tolerated_step_paths.len() as u32,
            tolerated_step_paths: ctx.tolerated_step_paths,
        },
    })
}

fn walk_steps(ctx: &mut WalkCtx<'_>, steps: &[Step], path: &str) -> Result<(), WalkError> {
    for (i, step) in steps.iter().enumerate() {
        let here = format!("{path}[{i}].{}", step.verb_name());
        let tolerant = match step {
            Step::If(s) => s.tolerant, // §11.6: If's tolerant gates predicate fields, not body errors
            other => other.options().tolerant,
        };
        match run_step(ctx, step, &here) {
            Ok(()) => {
                ctx.steps_run += 1;
                if step.options().confirms.is_some() {
                    ctx.confirm_outcome = EstablishmentConfirmOutcome::Satisfied;
                }
            }
            Err(e) if tolerant && !matches!(step, Step::If(_)) => {
                // Tolerant step failure: skip and continue (§11.6).
                let _ = e;
                ctx.steps_run += 1;
                ctx.tolerated_step_paths.push(here);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn step_declares_confirmation(step: &Step) -> bool {
    if step.options().confirms.is_some() {
        return true;
    }
    match step {
        Step::Acquire(step) => step_declares_confirmation(&step.from),
        Step::If(step) => step
            .then
            .iter()
            .chain(&step.else_branch)
            .any(step_declares_confirmation),
        Step::BleAwaitUntil(step) => step
            .failure_evidence
            .iter()
            .flat_map(|evidence| &evidence.steps)
            .chain(&step.on_each)
            .any(step_declares_confirmation),
        Step::Retry(step) => step
            .steps
            .iter()
            .chain(&step.on_failure)
            .any(step_declares_confirmation),
        _ => false,
    }
}

/// The scope slot an `acquire` delegate binds its result to — the delegate's
/// own explicit `capture_as`. `acquire` aliases THIS slot under its `name`, so
/// a delegate without one (e.g. a `bleNotify` using only field `capture`s) has
/// nothing for acquire to bind and is rejected rather than guessed at.
fn primary_capture_name(step: &Step) -> Option<&str> {
    match step {
        Step::BleRead(s) => Some(&s.capture_as),
        Step::BlePeripheralName(s) => Some(&s.capture_as),
        Step::BleNotify(s) => s.capture_as.as_deref(),
        Step::BleAwaitUntil(s) => s.capture_as.as_deref(),
        _ => None,
    }
}

fn run_step(ctx: &mut WalkCtx<'_>, step: &Step, here: &str) -> Result<(), WalkError> {
    let err = |message: String| WalkError {
        step: here.to_string(),
        kind: RetryFailureKind::Other,
        message,
        context: BTreeMap::new(),
    };
    match step {
        Step::BleConnect(_) => {
            ctx.responder.connect();
            ctx.subscriptions.clear();
            Ok(())
        }
        // The deterministic reference walker has no clock. Successful
        // traversal is sufficient to prove the authored delay is accepted;
        // the asynchronous dispatcher above owns elapsed-time behavior.
        Step::BleDelay(_) => Ok(()),
        Step::BleAwaitDisconnect(_) => {
            ctx.responder
                .await_disconnect()
                .map_err(|e| err(e.to_string()))?;
            ctx.subscriptions.clear();
            Ok(())
        }
        Step::BleRequestMtu(s) => {
            let negotiated = ctx
                .responder
                .request_mtu(s.requested_mtu)
                .map_err(|e| err(e.to_string()))?;
            // §11.4a: the checkpoint is the evidenced floor, not the request
            // target. No floor means any negotiated MTU succeeds.
            if let Some(minimum) = s.minimum_mtu {
                if negotiated < minimum {
                    return Err(err(format!(
                        "negotiated MTU {negotiated} < required {minimum}"
                    )));
                }
            }
            Ok(())
        }
        Step::BleDiscoverServices(_) => ctx
            .responder
            .discover_services()
            .map_err(|e| err(e.to_string())),
        Step::BleRead(s) => {
            let wire = ctx
                .responder
                .read(&s.gatt)
                .map_err(|e| err(e.to_string()))?;
            // §11.13 capture pipeline: bytes → transform chain → encoding.
            let bytes = eval::apply_transforms(&wire, &s.transform)
                .ok_or_else(|| err("transform chain failed".into()))?;
            let value = eval::decode_bytes(&bytes, s.encoding)
                .ok_or_else(|| err(format!("decode as {} failed", s.encoding.as_token())))?;
            ctx.scope.insert(s.capture_as.clone(), value);
            ctx.encodings.insert(s.capture_as.clone(), s.encoding);
            Ok(())
        }
        Step::BlePeripheralName(s) => {
            let raw = ctx
                .responder
                .peripheral_name()
                .map_err(|e| err(e.to_string()))?;
            // §11.4b: UTF-8 with any NUL terminator removed; a name that is
            // empty after the trim is unavailable and fails like an unserved
            // one.
            let name = eval::decode_bytes(raw.as_bytes(), Encoding::Utf8Cstring)
                .ok_or_else(|| err("peripheral name is not valid UTF-8".into()))?;
            if name.is_empty() {
                return Err(err("peripheral name unavailable".into()));
            }
            ctx.scope.insert(s.capture_as.clone(), name);
            ctx.encodings.insert(s.capture_as.clone(), Encoding::Utf8);
            Ok(())
        }
        Step::BleWrite(s) => {
            let bytes = resolve_value(ctx, &s.value).map_err(err)?;
            match &s.notification_fence {
                Some(notification_uuid) => {
                    ctx.responder
                        .write_with_notification_fence(&s.gatt, &bytes, notification_uuid)
                }
                None => ctx.responder.write(&s.gatt, &bytes),
            }
            .map_err(|e| err(e.to_string()))
        }
        Step::BleSubscribe(s) => {
            ensure_subscribed(ctx, &s.gatt, s.mode).map_err(|e| err(e.to_string()))
        }
        Step::BleNotify(s) => {
            ensure_subscribed(ctx, &s.gatt, s.mode).map_err(|e| err(e.to_string()))?;
            let payload = ctx
                .responder
                .take_notification(&s.gatt)
                .ok_or_else(|| err("no notification arrived (queue empty)".into()))?;
            let accepted = match &s.until {
                BleNotifyUntil::Any => true,
                BleNotifyUntil::Equals { value, encoding } => {
                    let want = eval::yaml_literal_to_bytes(value, *encoding)
                        .ok_or_else(|| err("until.equals value undecodable".into()))?;
                    payload == want
                }
                BleNotifyUntil::Matches { .. } => {
                    return Err(err(
                        "until.matches (regex) is unsupported in the reference walker".into(),
                    ));
                }
            };
            if !accepted {
                return Err(err("notification payload did not satisfy until".into()));
            }
            apply_value_captures(ctx, &payload, &s.capture_as, &s.capture);
            Ok(())
        }
        Step::BleAwaitUntil(s) => run_await_until(ctx, s, here),
        Step::BleWriteChunk(s) => run_write_chunk(ctx, s, here),
        Step::Acquire(s) => {
            // Run the delegate through `walk_steps` (a one-element slice) so its
            // OWN tolerant/retry options apply at its level rather than the
            // acquire's (#44 finding 2). Then alias the slot the delegate
            // explicitly declared it captures into, by name — not whatever key
            // a scope set-diff happens to surface, which mis-picks the
            // lexicographically-smallest key on a multi-capture delegate and
            // silently aliases nothing when the delegate overwrites a
            // pre-existing (e.g. recognize-seeded) key (#44 finding 1).
            walk_steps(
                ctx,
                std::slice::from_ref(s.from.as_ref()),
                &format!("{here}.from"),
            )?;
            let target = primary_capture_name(&s.from).ok_or_else(|| {
                err(format!(
                    "acquire delegate `{}` declares no capture_as to bind",
                    s.from.verb_name()
                ))
            })?;
            // A tolerant delegate that failed bound nothing — there is then no
            // value to alias, and that is not an error (its own tolerance
            // already decided to continue).
            if let Some(v) = ctx.scope.get(target).cloned() {
                if let Some(enc) = ctx.encodings.get(target).copied() {
                    ctx.encodings.insert(s.name.clone(), enc);
                }
                ctx.scope.insert(s.name.clone(), v);
            }
            Ok(())
        }
        Step::AcquireFirmware(s) => match &s.from {
            AcquireSource::BleRead { gatt, encoding } => {
                let wire = ctx.responder.read(gatt).map_err(|e| err(e.to_string()))?;
                let value = eval::decode_bytes(&wire, *encoding)
                    .ok_or_else(|| err(format!("decode as {} failed", encoding.as_token())))?;
                ctx.scope.insert("firmware".to_string(), value);
                ctx.encodings.insert("firmware".to_string(), *encoding);
                Ok(())
            }
            other => Err(err(format!(
                "acquireFirmware source {other:?} unsupported in the reference walker"
            ))),
        },
        Step::NikonLssAuthenticate(s) => {
            // Match the async executor: a new authentication invalidates any
            // prior session even when this attempt fails.
            ctx.nikon_lss_session = None;
            let client_device_id: [u8; 8] = resolve_value(ctx, &s.client_device_id)
                .map_err(&err)?
                .try_into()
                .map_err(|bytes: Vec<u8>| {
                    err(format!(
                        "clientDeviceId must resolve to exactly 8 bytes (got {})",
                        bytes.len()
                    ))
                })?;
            let nonce: [u8; 8] = resolve_value(ctx, &s.nonce)
                .map_err(&err)?
                .try_into()
                .map_err(|bytes: Vec<u8>| {
                    err(format!(
                        "nonce must resolve to exactly 8 bytes (got {})",
                        bytes.len()
                    ))
                })?;
            ensure_subscribed(ctx, &s.gatt, CccdMode::Indicate).map_err(|e| err(e.to_string()))?;
            let mut client = NikonLssClient::new(client_device_id, nonce);
            let stage1 = client
                .stage1_record()
                .map_err(|e| err(format!("LSS stage 1 failed: {e}")))?;
            ctx.responder
                .write_with_notification_fence(&s.gatt, &stage1, &s.gatt)
                .map_err(|e| err(e.to_string()))?;
            let stage2 = ctx
                .responder
                .take_notification(&s.gatt)
                .ok_or_else(|| err("no LSS stage 2 indication arrived".into()))?;
            let stage3 = client
                .handle_stage2(&stage2)
                .map_err(|e| err(format!("LSS stage 2 failed: {e}")))?;
            ctx.responder
                .write_with_notification_fence(&s.gatt, &stage3, &s.gatt)
                .map_err(|e| err(e.to_string()))?;
            let stage4 = ctx
                .responder
                .take_notification(&s.gatt)
                .ok_or_else(|| err("no LSS stage 4 indication arrived".into()))?;
            ctx.nikon_lss_session = Some(
                client
                    .finish_stage4(&stage4)
                    .map_err(|e| err(format!("LSS stage 4 failed: {e}")))?,
            );
            Ok(())
        }
        Step::NikonLssReadConnectionConfiguration(s) => {
            let session = ctx
                .nikon_lss_session
                .as_ref()
                .ok_or_else(|| err("Nikon LSS session is not authenticated".into()))?;
            let wire = ctx
                .responder
                .read(&s.gatt)
                .map_err(|e| err(e.to_string()))?;
            let config = session
                .decode_connection_configuration(&wire)
                .map_err(|e| err(format!("LSS connection configuration failed: {e}")))?;
            bind_nikon_connection_configuration(ctx, s, config);
            Ok(())
        }
        Step::If(s) => {
            let field_value = ctx.scope.get(&s.condition.field);
            let holds = match field_value {
                None if s.tolerant => false, // §11.6: unbound field → false
                None => {
                    return Err(err(format!(
                        "predicate field '{}' unbound in scope",
                        s.condition.field
                    )));
                }
                Some(actual) => predicate_holds(actual, s.condition.op, &s.condition.value),
            };
            let branch = if holds { &s.then } else { &s.else_branch };
            let branch_path = format!("{here}.{}", if holds { "then" } else { "else" });
            walk_steps(ctx, branch, &branch_path)
        }
        Step::Retry(s) => {
            let mut attempts = 0;
            loop {
                match walk_steps(ctx, &s.steps, &format!("{here}.steps")) {
                    Ok(()) => return Ok(()),
                    Err(mut body_error) => {
                        if body_error.kind != s.when_failure {
                            return Err(body_error);
                        }
                        walk_steps(ctx, &s.on_failure, &format!("{here}.onFailure"))?;
                        let actual = ctx.scope.get(&s.retry_when.field).ok_or_else(|| {
                            err(format!(
                                "retryWhen field '{}' unbound in scope",
                                s.retry_when.field
                            ))
                        })?;
                        let should_retry =
                            predicate_holds(actual, s.retry_when.op, &s.retry_when.value);
                        attempts += 1;
                        if !should_retry || attempts >= s.max_attempts {
                            body_error
                                .context
                                .extend(s.failure_context.iter().filter_map(|key| {
                                    ctx.scope.get(key).map(|value| (key.clone(), value.clone()))
                                }));
                            return Err(body_error);
                        }
                    }
                }
            }
        }
        Step::UsbClaim(_)
        | Step::UsbBulkOut(_)
        | Step::UsbBulkIn(_)
        | Step::UsbAwaitInterrupt(_) => Err(err(
            "USB establishment verbs are unsupported in the BLE reference walker".into(),
        )),
    }
}

fn ensure_subscribed(ctx: &mut WalkCtx<'_>, gatt: &str, mode: CccdMode) -> Result<(), BleError> {
    let key = (gatt.to_string(), matches!(mode, CccdMode::Indicate));
    if ctx.subscriptions.contains(&key) {
        return Ok(());
    }
    ctx.responder.subscribe(gatt, mode)?;
    ctx.subscriptions.insert(key);
    Ok(())
}

/// Bind a value (read result / notification payload) into scope: the whole
/// value under `capture_as` (hex), then each field capture through the
/// §11.13 pipeline (window → transform → encoding). Fail-soft: a capture
/// whose window/transform/decode fails is skipped, never an error. Shared by
/// `bleNotify` and each `bleAwaitUntil` iteration.
fn apply_value_captures(
    ctx: &mut WalkCtx<'_>,
    value: &[u8],
    capture_as: &Option<String>,
    captures: &[NotifyCapture],
) {
    if let Some(name) = capture_as {
        ctx.scope.insert(name.clone(), eval::hex_lower(value));
        ctx.encodings.insert(name.clone(), Encoding::Bytes);
    }
    for cap in captures {
        let end = match cap.length {
            Some(l) => cap.at.saturating_add(l),
            None => value.len(),
        };
        if cap.at > value.len() || end > value.len() {
            continue;
        }
        let Some(bytes) = eval::apply_transforms(&value[cap.at..end], &cap.transform) else {
            continue;
        };
        if let Some(decoded) = eval::decode_bytes(&bytes, cap.encoding) {
            ctx.scope.insert(cap.name.clone(), decoded);
            ctx.encodings.insert(cap.name.clone(), cap.encoding);
        }
    }
}

/// Execute a `bleAwaitUntil` step (§11.15): observe the source until `until`
/// holds over scope, running `on_each` between unsatisfied iterations.
/// Deterministic timeout = source exhaustion or [`MAX_AWAIT_ITERS`].
fn run_await_until(
    ctx: &mut WalkCtx<'_>,
    s: &BleAwaitUntilStep,
    here: &str,
) -> Result<(), WalkError> {
    let err = |message: String| WalkError {
        step: here.to_string(),
        kind: RetryFailureKind::Other,
        message,
        context: BTreeMap::new(),
    };
    // CCCD-enable once up front for a notify source (the camera then streams).
    if let AwaitSource::Notify { gatt, mode, .. } = &s.source {
        ensure_subscribed(ctx, gatt, *mode).map_err(|e| err(e.to_string()))?;
    }
    let mut seed_pending = matches!(
        &s.source,
        AwaitSource::Notify {
            seed_read: true,
            ..
        }
    );
    for _ in 0..MAX_AWAIT_ITERS {
        // Observe one value.
        let value = match &s.source {
            AwaitSource::Read { gatt } => {
                ctx.responder.read(gatt).map_err(|e| err(e.to_string()))?
            }
            AwaitSource::Notify { gatt, .. } => {
                if seed_pending {
                    seed_pending = false;
                    ctx.responder.read(gatt).map_err(|e| err(e.to_string()))?
                } else {
                    match ctx.responder.take_notification(gatt) {
                        Some(p) => p,
                        None => {
                            return Err(await_deadline_error(
                                here,
                                "awaited notification never arrived (source exhausted before `until`)"
                                    .into(),
                            ));
                        }
                    }
                }
            }
        };
        apply_value_captures(ctx, &value, &s.capture_as, &s.capture);

        // Satisfied? `until` is a Predicate over scope (the `if` vocabulary).
        let satisfied = match ctx.scope.get(&s.until.field) {
            Some(actual) => predicate_holds(actual, s.until.op, &s.until.value),
            // An unbound field can't satisfy the condition; keep observing
            // (a capture too short to bind it is the deterministic analogue
            // of "the camera hasn't reported it yet").
            None => false,
        };
        if satisfied {
            return Ok(());
        }
        if s.fail_when.as_ref().is_some_and(|predicate| {
            ctx.scope
                .get(&predicate.field)
                .is_some_and(|actual| predicate_holds(actual, predicate.op, &predicate.value))
        }) {
            let predicate = s.fail_when.as_ref().expect("matched above");
            let confirmed = match &s.failure_evidence {
                None => true,
                Some(evidence) => {
                    ctx.scope.remove(&evidence.when.field);
                    ctx.encodings.remove(&evidence.when.field);
                    walk_steps(
                        ctx,
                        &evidence.steps,
                        &format!("{here}.failureEvidence.steps"),
                    )?;
                    ctx.scope.get(&evidence.when.field).is_some_and(|actual| {
                        predicate_holds(actual, evidence.when.op, &evidence.when.value)
                    })
                }
            };
            if confirmed {
                let evidence = s
                    .failure_evidence
                    .as_ref()
                    .map_or(String::new(), |evidence| {
                        format!(
                            "; `failureEvidence.when` matched ({} {} {})",
                            evidence.when.field,
                            evidence.when.op.as_token(),
                            evidence.when.value
                        )
                    });
                return Err(WalkError {
                    step: here.to_string(),
                    kind: RetryFailureKind::ConditionRejected,
                    message: format!(
                        "`failWhen` matched ({} {} {}){}",
                        predicate.field,
                        predicate.op.as_token(),
                        predicate.value,
                        evidence
                    ),
                    context: s
                        .rejection_reason
                        .iter()
                        .map(|reason| (AWAIT_REJECTION_REASON_KEY.to_string(), reason.clone()))
                        .collect(),
                });
            }
        }
        // Not yet: act, then observe again. interval_ms is dispatcher cadence
        // — the deterministic walker doesn't sleep.
        walk_steps(ctx, &s.on_each, &format!("{here}.onEach"))?;
    }
    Err(await_deadline_error(
        here,
        format!(
            "`until` ({} {} {}) not satisfied within {MAX_AWAIT_ITERS} observations",
            s.until.field,
            s.until.op.as_token(),
            s.until.value
        ),
    ))
}

fn await_deadline_error(here: &str, message: String) -> WalkError {
    WalkError {
        step: here.to_string(),
        kind: RetryFailureKind::DeadlineExceeded,
        message,
        context: BTreeMap::new(),
    }
}

/// Execute a `bleWriteChunk` (#112): frame + write ONE window of the host blob,
/// selected by the captured chunk index. The walker owns the slice math and the
/// frame assembly; the manifest declares only policy. Frame windows are
/// indexed `0..full`, then a final remainder window uses `sentinel_index`
/// (the camera's `0xffff` last chunk, which carries real data, not an empty frame).
fn run_write_chunk(
    ctx: &mut WalkCtx<'_>,
    s: &BleWriteChunkStep,
    here: &str,
) -> Result<(), WalkError> {
    let err = |message: String| WalkError {
        step: here.to_string(),
        kind: RetryFailureKind::Other,
        message,
        context: BTreeMap::new(),
    };

    // The host supplies the whole blob once as a bytes-raw hex param (#114).
    let raw = ctx
        .runtime_params
        .get(&s.source)
        .ok_or_else(|| err(format!("source slot '{}' unbound", s.source)))?;
    let blob = eval::scope_string_to_bytes(raw, Some(Encoding::BytesRaw))
        .ok_or_else(|| err(format!("source '{}' undecodable", s.source)))?;

    // The captured chunk index (a bleAwaitUntil capture of the notification) names
    // which window to write — `sentinel_index` is the final remainder window.
    let captured = ctx
        .scope
        .get(&s.index)
        .ok_or_else(|| err(format!("index slot '{}' unbound in scope", s.index)))?;
    let idx: u64 = captured.parse().map_err(|_| {
        err(format!(
            "index '{}' = {captured:?} is not an integer",
            s.index
        ))
    })?;

    let frame = s
        .encode_chunk(&blob, idx)
        .map_err(|error| err(error.to_string()))?;

    ctx.responder
        .write(&s.gatt, &frame)
        .map_err(|e| err(e.to_string()))
}

fn predicate_holds(actual: &str, op: PredicateOp, expected: &str) -> bool {
    // Numeric compare when both sides parse; string compare otherwise.
    let nums = (actual.parse::<i64>().ok(), expected.parse::<i64>().ok());
    match op {
        PredicateOp::Eq => actual == expected,
        PredicateOp::Ne => actual != expected,
        PredicateOp::Gt | PredicateOp::Gte | PredicateOp::Lt | PredicateOp::Lte => {
            let ord = match nums {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => actual.cmp(expected),
            };
            match op {
                PredicateOp::Gt => ord.is_gt(),
                PredicateOp::Gte => ord.is_ge(),
                PredicateOp::Lt => ord.is_lt(),
                PredicateOp::Lte => ord.is_le(),
                _ => unreachable!(),
            }
        }
        PredicateOp::In => expected.split(',').map(str::trim).any(|v| v == actual),
    }
}

fn resolve_value(ctx: &WalkCtx<'_>, value: &StepValue) -> Result<Vec<u8>, String> {
    match value {
        StepValue::Literal { literal } => eval::yaml_literal_to_bytes(literal, None)
            .ok_or_else(|| "literal undecodable".to_string()),
        StepValue::Template {
            template,
            transform,
        } => {
            let mut out = String::new();
            let mut rest = template.as_str();
            while let Some(open) = rest.find('{') {
                out.push_str(&rest[..open]);
                let Some(close) = rest[open..].find('}') else {
                    return Err(format!("template '{template}': unclosed brace"));
                };
                let name = &rest[open + 1..open + close];
                let v = ctx
                    .scope
                    .get(name)
                    .or_else(|| ctx.runtime_params.get(name))
                    .ok_or_else(|| format!("template ref '{{{name}}}' unbound"))?;
                out.push_str(v);
                rest = &rest[open + close + 1..];
            }
            out.push_str(rest);
            eval::apply_transforms(out.as_bytes(), transform)
                .ok_or_else(|| "transform chain failed".to_string())
        }
        StepValue::Runtime {
            runtime,
            encoding,
            transform,
        } => {
            let v = ctx
                .runtime_params
                .get(runtime)
                .ok_or_else(|| format!("runtime slot '{runtime}' unbound"))?;
            let bytes = eval::scope_string_to_bytes(v, *encoding)
                .ok_or_else(|| format!("runtime '{runtime}' undecodable"))?;
            eval::apply_transforms(&bytes, transform)
                .ok_or_else(|| "transform chain failed".to_string())
        }
        StepValue::Captured {
            captured,
            transform,
        } => {
            let v = ctx
                .scope
                .get(captured)
                .ok_or_else(|| format!("captured '{captured}' unbound in scope"))?;
            let bytes = eval::scope_string_to_bytes(v, ctx.encodings.get(captured).copied())
                .ok_or_else(|| format!("captured '{captured}' undecodable"))?;
            eval::apply_transforms(&bytes, transform)
                .ok_or_else(|| "transform chain failed".to_string())
        }
    }
}

fn bind_nikon_connection_configuration(
    ctx: &mut WalkCtx<'_>,
    step: &camera_config::index::NikonLssReadConnectionConfigurationStep,
    config: NikonConnectionConfiguration,
) {
    for name in [
        &step.ssid_capture_as,
        &step.password_capture_as,
        &step.security_mode_capture_as,
    ] {
        ctx.scope.remove(name);
        ctx.encodings.remove(name);
    }
    if let Some(name) = &step.spp_max_length_capture_as {
        ctx.scope.remove(name);
        ctx.encodings.remove(name);
    }
    ctx.scope
        .insert(step.flags_capture_as.clone(), config.flags.to_string());
    ctx.encodings
        .insert(step.flags_capture_as.clone(), Encoding::U8);
    if let Some(wifi) = config.wifi {
        ctx.scope.insert(step.ssid_capture_as.clone(), wifi.ssid);
        ctx.encodings
            .insert(step.ssid_capture_as.clone(), Encoding::Utf8);
        ctx.scope
            .insert(step.password_capture_as.clone(), wifi.password);
        ctx.encodings
            .insert(step.password_capture_as.clone(), Encoding::Utf8);
        ctx.scope.insert(
            step.security_mode_capture_as.clone(),
            wifi.security.as_token().to_string(),
        );
        ctx.encodings
            .insert(step.security_mode_capture_as.clone(), Encoding::Utf8);
    }
    if let (Some(name), Some(length)) = (&step.spp_max_length_capture_as, config.spp_maximum_length)
    {
        ctx.scope.insert(name.clone(), length.to_string());
        ctx.encodings.insert(name.clone(), Encoding::U32Le);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_released_notifications_keeps_unreleased_and_uncaused_entries() {
        let mut responder = BleResponder::new(["N".to_string(), "W".to_string()])
            .queue_notification("M", &[0xaa])
            .queue_notification("N", &[0xee])
            .queue_notification_after_fenced_write("N", "W", 1, &[0x01])
            .queue_notification_after_fenced_write("N", "W", 2, &[0x02]);
        responder.connect();
        responder.discover_services().unwrap();
        responder.subscribe("N", CccdMode::Notify).unwrap();
        responder.subscribe("M", CccdMode::Notify).unwrap();
        responder
            .write_with_notification_fence("W", &[0x00], "N")
            .unwrap();
        responder.discard_released_notifications("N");
        // The fence already dropped the uncaused 0xee; ordinal 1 is released
        // and discarded; ordinal 2 still waits for its write.
        assert_eq!(responder.take_notification("N"), None);
        responder
            .write_with_notification_fence("W", &[0x00], "N")
            .unwrap();
        assert_eq!(responder.take_notification("N"), Some(vec![0x02]));
        // An entry with no fenced-write cause is never discarded.
        responder.discard_released_notifications("M");
        assert_eq!(responder.take_notification("M"), Some(vec![0xaa]));
    }

    #[test]
    fn pairing_key_gate_enforces_key_ungated_att_errors_and_reconnect_reset() {
        let key = "KEY";
        let secret = "SECRET";
        let ungated = "UNGATED";
        let att_err = "ATT_ERR";
        let expected = [0x09, 0x5e, 0xe9, 0x04];

        let mut responder = BleResponder::new([secret, ungated].map(String::from))
            .serve_read(secret, b"ssid")
            .serve_read(ungated, b"serial")
            .serve_read(att_err, b"model")
            .with_pairing_key_gate(key, &expected)
            .with_ungated_characteristic(ungated)
            .with_locked_att_error(att_err, 0x80);

        // Wrong key as first write drops the link.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(
            responder.write(key, &[0xff, 0xff, 0xff, 0xff]),
            Err(BleError::PeerDisconnected)
        );
        assert_eq!(responder.log().last(), Some(&BleEvent::PeerDisconnect));
        assert_eq!(responder.read(ungated), Err(BleError::NotConnected));

        // Reconnect: ungated read succeeds, locked ATT error keeps link open.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(responder.read(ungated).unwrap(), b"serial");
        assert_eq!(
            responder.read(att_err),
            Err(BleError::AttError {
                uuid: att_err.to_string(),
                code: 0x80,
            })
        );
        // Link stayed open after ATT error.
        assert_eq!(responder.read(ungated).unwrap(), b"serial");

        // Locked read on a gated characteristic drops the link.
        assert_eq!(responder.read(secret), Err(BleError::PeerDisconnected));
        assert_eq!(responder.read(ungated), Err(BleError::NotConnected));

        // Reconnect and unlock with the expected key.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        assert_eq!(responder.read(secret).unwrap(), b"ssid");
        assert_eq!(responder.read(att_err).unwrap(), b"model");
        responder.subscribe(secret, CccdMode::Indicate).unwrap();

        // Wrong key after unlock still drops the link and locks the gate.
        assert_eq!(
            responder.write(key, &[0xff, 0xff, 0xff, 0xff]),
            Err(BleError::PeerDisconnected)
        );
        assert_eq!(responder.read(secret), Err(BleError::NotConnected));

        // Fresh connect requires the key again.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(responder.read(secret), Err(BleError::PeerDisconnected));
    }

    #[test]
    fn pairing_key_gate_rejects_key_read_subscribe_and_fenced_write_while_locked() {
        let key = "KEY";
        let target = "TARGET";
        let notify = "NOTIFY";
        let expected = [0x01, 0x02, 0x03, 0x04];

        let mut responder = BleResponder::new([target, notify].map(String::from))
            .serve_read(key, &[0xaa])
            .queue_notification(notify, &[0xee])
            .queue_notification_after_fenced_write(notify, target, 1, &[0x01])
            .with_pairing_key_gate(key, &expected);

        // Read on key_uuid while locked is not exempted.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(responder.read(key), Err(BleError::PeerDisconnected));

        // Subscribe on key_uuid while locked is not exempted.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(
            responder.subscribe(key, CccdMode::Notify),
            Err(BleError::PeerDisconnected)
        );

        // Fenced write while locked drops link without releasing or discarding notifications.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(
            responder.write_with_notification_fence(target, &[0x04, 0x00], notify),
            Err(BleError::PeerDisconnected)
        );
        assert_eq!(responder.take_notification(notify), None);
        // Reconnect, unlock, and subscribe: the pre-existing uncaused
        // notification is untouched, and ordinal 1 is still unreleased.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        responder.subscribe(notify, CccdMode::Notify).unwrap();
        assert_eq!(responder.take_notification(notify), Some(vec![0xee]));
        assert_eq!(responder.take_notification(notify), None);

        // Preflight failure (exact-write mismatch) does not unlock the gate.
        let mut scripted = BleResponder::new([target].map(String::from))
            .serve_read(target, b"ok")
            .expect_exact_write(target, &[0x00])
            .with_pairing_key_gate(key, &expected);
        scripted.connect();
        scripted.discover_services().unwrap();
        assert!(matches!(
            scripted.write(key, &expected),
            Err(BleError::UnexpectedWrite { .. })
        ));
        assert_eq!(scripted.read(target), Err(BleError::PeerDisconnected));
    }

    #[test]
    fn take_notification_requires_active_subscription_and_clears_on_disconnect_or_reconnect() {
        let notify = "NOTIFY";
        let key = "KEY";
        let expected = [0x09, 0x5e, 0xe9, 0x04];
        let mut responder = BleResponder::new([notify.to_string()])
            .queue_notification(notify, &[0x01, 0x00])
            .queue_notification(notify, &[0x02, 0x00])
            .queue_peer_disconnect()
            .with_pairing_key_gate(key, &expected);

        // Disconnected and undiscovered links cannot deliver notifications.
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), None);

        responder.connect();
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), None);

        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        // Connected and discovered, but not subscribed.
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), None);

        // Subscribing enables delivery regardless of Notify vs Indicate mode.
        responder.subscribe(notify, CccdMode::Indicate).unwrap();
        assert!(responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), Some(vec![0x01, 0x00]));

        // Reconnect clears active subscriptions while preserving history log.
        responder.connect();
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.subscribed(), vec![notify]);
        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        assert_eq!(responder.take_notification(notify), None);

        // Peer disconnect clears active subscriptions.
        responder.subscribe(notify, CccdMode::Notify).unwrap();
        assert!(responder.is_subscribed(notify));
        responder.await_disconnect().unwrap();
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), None);

        // Gate-triggered link drop clears active subscriptions.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        responder.subscribe(notify, CccdMode::Indicate).unwrap();
        assert!(responder.is_subscribed(notify));
        assert_eq!(
            responder.write(key, &[0xff, 0xff, 0xff, 0xff]),
            Err(BleError::PeerDisconnected)
        );
        assert!(!responder.is_subscribed(notify));
        assert_eq!(responder.take_notification(notify), None);

        // Resubscribing after a fresh connection delivers the remaining entry.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected).unwrap();
        responder.subscribe(notify, CccdMode::Indicate).unwrap();
        assert_eq!(responder.take_notification(notify), Some(vec![0x02, 0x00]));
    }

    #[test]
    fn ap_client_wait_models_launch_duplicate_expiry_and_relaunch() {
        let launch = "LAUNCH";
        let ap_state = "AP_STATE";
        let key = "KEY";
        let expected_key = [0x09, 0x5e, 0xe9, 0x04];

        let mut responder = BleResponder::new([launch, ap_state].map(String::from))
            .with_pairing_key_gate(key, &expected_key)
            .with_ap_client_wait(
                launch,
                Some(&[0x04, 0x00]),
                ap_state,
                &[0x01, 0x00],
                &[0x00, 0x00],
            );

        // Locked launch write drops the link without activating AP wait.
        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(
            responder.write(launch, &[0x04, 0x00]),
            Err(BleError::PeerDisconnected)
        );
        assert!(!responder.ap_wait_active());
        assert_eq!(responder.ap_wait_generation(), 0);

        // Unlock, subscribe, and verify initial state.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected_key).unwrap();
        responder.subscribe(ap_state, CccdMode::Indicate).unwrap();
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x00, 0x00]);
        assert!(!responder.expire_ap_wait());

        // Non-matching launch payload does not start AP wait.
        responder.write(launch, &[0x01, 0x00]).unwrap();
        assert!(!responder.ap_wait_active());
        assert_eq!(responder.ap_wait_generation(), 0);
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x00, 0x00]);
        assert_eq!(responder.take_notification(ap_state), None);

        // Matching launch activates AP wait, updates read value, and queues indication.
        responder.write(launch, &[0x04, 0x00]).unwrap();
        assert!(responder.ap_wait_active());
        assert_eq!(responder.ap_wait_generation(), 1);
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x01, 0x00]);
        assert_eq!(
            responder.take_notification(ap_state),
            Some(vec![0x01, 0x00])
        );

        // Duplicate launch while active produces no new indication and keeps generation.
        responder.write(launch, &[0x04, 0x00]).unwrap();
        assert!(responder.ap_wait_active());
        assert_eq!(responder.ap_wait_generation(), 1);
        assert_eq!(responder.take_notification(ap_state), None);

        // Expiry resets AP state to 00 00 and queues indication.
        assert!(responder.expire_ap_wait());
        assert!(!responder.ap_wait_active());
        assert!(!responder.expire_ap_wait());
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x00, 0x00]);
        assert_eq!(
            responder.take_notification(ap_state),
            Some(vec![0x00, 0x00])
        );

        // A second launch after expiry activates cleanly with incremented generation.
        responder.write(launch, &[0x04, 0x00]).unwrap();
        assert!(responder.ap_wait_active());
        assert_eq!(responder.ap_wait_generation(), 2);
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x01, 0x00]);
        assert_eq!(
            responder.take_notification(ap_state),
            Some(vec![0x01, 0x00])
        );
    }

    #[test]
    fn ap_client_wait_updates_reads_without_queuing_when_unsubscribed() {
        let launch = "LAUNCH";
        let ap_state = "AP_STATE";

        let mut responder = BleResponder::new([launch, ap_state].map(String::from))
            .serve_read_sequence(ap_state, vec![vec![0x00, 0x00], vec![0x02, 0x00]])
            .with_ap_client_wait(launch, None, ap_state, &[0x01, 0x00], &[0x00, 0x00]);

        responder.connect();
        responder.discover_services().unwrap();
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x00, 0x00]);

        // Unsubscribed launch updates read state (clearing any read sequence)
        // and queues no indication.
        responder.write(launch, &[0x04, 0x00]).unwrap();
        assert!(responder.ap_wait_active());
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x01, 0x00]);
        assert_eq!(responder.take_notification(ap_state), None);

        // Unsubscribed expiry restores read state to 00 00 without queuing.
        assert!(responder.expire_ap_wait());
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x00, 0x00]);

        // Late subscribe receives none of the earlier transitions.
        responder.subscribe(ap_state, CccdMode::Indicate).unwrap();
        assert_eq!(responder.take_notification(ap_state), None);
    }

    #[test]
    fn walk_establishment_clears_subscriptions_across_disconnect_and_reconnect() {
        use camera_config::index::{
            BleAwaitDisconnectStep, BleConnectStep, BleDiscoverServicesStep, BleNotifyStep,
            StepOptions,
        };

        let notify = "NOTIFY";
        let mut responder = BleResponder::new([notify.to_string()])
            .queue_notification(notify, &[0x01, 0x00])
            .queue_notification(notify, &[0x02, 0x00])
            .queue_peer_disconnect();

        let notify_step = || {
            Step::BleNotify(BleNotifyStep {
                gatt: notify.to_string(),
                until: BleNotifyUntil::Any,
                capture_as: Some("last".to_string()),
                capture: Vec::new(),
                mode: CccdMode::Indicate,
                timeout_ms: 1000,
                opts: StepOptions::default(),
            })
        };
        let steps = vec![
            Step::BleConnect(BleConnectStep::default()),
            Step::BleDiscoverServices(BleDiscoverServicesStep::default()),
            notify_step(),
            Step::BleAwaitDisconnect(BleAwaitDisconnectStep {
                timeout_ms: 1000,
                opts: StepOptions::default(),
            }),
            Step::BleConnect(BleConnectStep::default()),
            Step::BleDiscoverServices(BleDiscoverServicesStep::default()),
            notify_step(),
        ];

        let outcome = walk_establishment(
            &mut responder,
            &steps,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("walk re-subscribes after disconnect and reconnect");
        assert_eq!(outcome.scope.get("last").map(String::as_str), Some("0200"));
        assert_eq!(responder.subscribed(), vec![notify, notify]);
    }

    #[test]
    fn ap_client_wait_indications_clear_on_reconnect_and_gate_drop_while_scripted_entries_survive()
    {
        let key = "KEY";
        let expected_key = [0x09, 0x5e, 0xe9, 0x04];
        let launch = "LAUNCH";
        let ap_state = "AP_STATE";
        let scripted = "SCRIPTED";

        let mut responder = BleResponder::new([launch, ap_state, scripted].map(String::from))
            .with_pairing_key_gate(key, &expected_key)
            .queue_notification(scripted, &[0xaa])
            .with_ap_client_wait(
                launch,
                Some(&[0x04, 0x00]),
                ap_state,
                &[0x01, 0x00],
                &[0x00, 0x00],
            );

        // Subscribed link launches and read-polls without calling take_notification.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected_key).unwrap();
        responder.subscribe(ap_state, CccdMode::Indicate).unwrap();
        responder.write(launch, &[0x04, 0x00]).unwrap();
        assert_eq!(responder.read(ap_state).unwrap(), vec![0x01, 0x00]);

        // Reconnecting clears the unconsumed AP-wait launch indication, while
        // pre-scripted notifications remain intact.
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected_key).unwrap();
        responder.subscribe(ap_state, CccdMode::Indicate).unwrap();
        responder.subscribe(scripted, CccdMode::Notify).unwrap();
        assert_eq!(responder.take_notification(ap_state), None);
        assert_eq!(responder.take_notification(scripted), Some(vec![0xaa]));

        // Expiry queues a dynamic indication; a pairing-key gate drop clears it.
        assert!(responder.expire_ap_wait());
        assert_eq!(
            responder.write(key, &[0xff, 0xff, 0xff, 0xff]),
            Err(BleError::PeerDisconnected)
        );
        responder.connect();
        responder.discover_services().unwrap();
        responder.write(key, &expected_key).unwrap();
        responder.subscribe(ap_state, CccdMode::Indicate).unwrap();
        assert_eq!(responder.take_notification(ap_state), None);
    }
}
