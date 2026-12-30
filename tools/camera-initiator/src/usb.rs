//! Standalone raw USB inventory through the shared establishment and action executors.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use camera_config::{ActionOutcome, PayloadMetadata, PayloadMetadataBuilder};
use camera_protocol_ffi::{
    run_initiator_action, run_usb_establishment, ActionInvocationRequest, ActionVerb, ConfigStore,
    ConnectionActivityEvent, ConnectionActivityObserver, EntryStep, EstablishmentPlan,
    FfiSessionOwnership, Platform, PtpExecutorTransport, PtpFraming, PtpSessionOpenResult,
    PtpStreamingTransport, PtpTransportError, SocketRole, Step, StepObserver, StepReport,
    StepValue, UsbExecutorTransport, UsbTransportError,
};
use nusb::transfer::{Buffer, Bulk, In, Out};
use ptp_core::{DeviceInfo, OperationRequest, PtpIpPacket};
use serde::Serialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::idle::{IdleEnd, IdleObservation};
use crate::session::SessionLifecycle;
use crate::{prepare_action_request, TraceWriter};

const TRANSFER_LIMIT: usize = 64 * 1024;
const HEADER_LENGTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbEndpointDescriptor {
    pub address: u8,
    pub transfer_type: UsbTransferType,
    pub max_packet_size: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsbTransferType {
    Bulk,
    Interrupt,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbInterfaceDescriptor {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<UsbEndpointDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbSelection {
    pub interface: u8,
    pub bulk_in: u8,
    pub bulk_out: u8,
    pub interrupt_in: u8,
}

/// Select one default alternate setting with an unambiguous descriptor-derived endpoint set.
pub fn select_usb_interface(
    descriptors: &[UsbInterfaceDescriptor],
    triple: (u8, u8, u8),
) -> Result<UsbSelection> {
    let matching = descriptors
        .iter()
        .filter(|d| d.alternate == 0 && (d.class, d.subclass, d.protocol) == triple)
        .collect::<Vec<_>>();
    let [descriptor] = matching.as_slice() else {
        bail!("USB interface triple {triple:?} must match exactly one default alternate setting")
    };
    let endpoint = |kind, incoming| -> Result<u8> {
        let matches = descriptor
            .endpoints
            .iter()
            .filter(|ep| ep.transfer_type == kind && (ep.address & 0x80 != 0) == incoming)
            .collect::<Vec<_>>();
        let [ep] = matches.as_slice() else {
            bail!(
                "USB interface {} has no unique {kind:?} {} endpoint",
                descriptor.number,
                if incoming { "IN" } else { "OUT" }
            )
        };
        if ep.address & 0x0f == 0
            || ep.address & 0x70 != 0
            || ep.max_packet_size == 0
            || ep.max_packet_size > 1024
        {
            bail!("invalid USB endpoint descriptor")
        }
        Ok(ep.address)
    };
    let selection = UsbSelection {
        interface: descriptor.number,
        bulk_in: endpoint(UsbTransferType::Bulk, true)?,
        bulk_out: endpoint(UsbTransferType::Bulk, false)?,
        interrupt_in: endpoint(UsbTransferType::Interrupt, true)?,
    };
    if selection.bulk_in == selection.interrupt_in {
        bail!("USB bulk and interrupt endpoints share an address")
    }
    Ok(selection)
}

/// Host USB boundary. Implementations never detach another driver's interface.
/// Dropping an I/O future must cancel its endpoint transfers.
#[async_trait]
pub trait UsbInventoryIo: Send + Sync {
    fn descriptors(&self) -> &[UsbInterfaceDescriptor];
    async fn claim(&mut self, selection: &UsbSelection) -> Result<()>;
    async fn write(&mut self, endpoint: u8, bytes: &[u8]) -> Result<usize>;
    async fn read(&mut self, endpoint: u8, max_length: usize) -> Result<Vec<u8>>;
    async fn release(&mut self) -> Result<()>;
}

/// Native adapter. Opening and descriptor inspection do not claim an interface.
pub struct NativeUsbIo {
    device: Option<nusb::Device>,
    interface: Option<nusb::Interface>,
    descriptors: Vec<UsbInterfaceDescriptor>,
    buffered: VecDeque<u8>,
}

impl NativeUsbIo {
    pub async fn open_selected(bus: &str, address: u8) -> Result<Self> {
        if bus.is_empty() || address == 0 || address > 127 {
            bail!("explicit USB bus and device address (1..127) are required")
        }
        let matches = nusb::list_devices()
            .await
            .context("enumerate USB devices")?
            .filter(|device| device.bus_id() == bus && device.device_address() == address)
            .collect::<Vec<_>>();
        let [info] = matches.as_slice() else {
            bail!("explicit USB bus/address did not match exactly one available device")
        };
        let device = info
            .open()
            .await
            .context("open explicitly selected USB device")?;
        let descriptors = device
            .active_configuration()
            .context("read active USB configuration")?
            .interface_alt_settings()
            .map(|interface| UsbInterfaceDescriptor {
                number: interface.interface_number(),
                alternate: interface.alternate_setting(),
                class: interface.class(),
                subclass: interface.subclass(),
                protocol: interface.protocol(),
                endpoints: interface
                    .endpoints()
                    .map(|ep| UsbEndpointDescriptor {
                        address: ep.address(),
                        transfer_type: match ep.transfer_type() {
                            nusb::descriptors::TransferType::Bulk => UsbTransferType::Bulk,
                            nusb::descriptors::TransferType::Interrupt => {
                                UsbTransferType::Interrupt
                            }
                            _ => UsbTransferType::Other,
                        },
                        max_packet_size: ep.max_packet_size(),
                    })
                    .collect(),
            })
            .collect();
        Ok(Self {
            device: Some(device),
            interface: None,
            descriptors,
            buffered: VecDeque::new(),
        })
    }
}

#[async_trait]
impl UsbInventoryIo for NativeUsbIo {
    fn descriptors(&self) -> &[UsbInterfaceDescriptor] {
        &self.descriptors
    }

    async fn claim(&mut self, selection: &UsbSelection) -> Result<()> {
        if self.interface.is_some() {
            bail!("USB interface already claimed")
        }
        // claim_interface does not invoke nusb's separate detach_and_claim_interface API.
        self.interface = Some(
            self.device
                .as_ref()
                .context("USB device closed")?
                .claim_interface(selection.interface)
                .await
                .context("claim USB interface without detaching its owner")?,
        );
        if self.interface.as_ref().unwrap().get_alt_setting() != 0 {
            self.interface.take();
            bail!("USB inventory requires the default alternate setting")
        }
        Ok(())
    }

    async fn write(&mut self, endpoint: u8, bytes: &[u8]) -> Result<usize> {
        let interface = self
            .interface
            .as_ref()
            .context("USB interface is not claimed")?;
        let mut pipe = interface.endpoint::<Bulk, Out>(endpoint)?;
        pipe.submit(bytes.to_vec().into());
        let completion = pipe.next_complete().await;
        completion.status.context("USB bulk OUT")?;
        Ok(completion.actual_len)
    }

    async fn read(&mut self, endpoint: u8, max_length: usize) -> Result<Vec<u8>> {
        if !self.buffered.is_empty() {
            let count = max_length.min(self.buffered.len());
            return Ok(self.buffered.drain(..count).collect());
        }
        let interface = self
            .interface
            .as_ref()
            .context("USB interface is not claimed")?;
        let mut pipe = interface.endpoint::<Bulk, In>(endpoint)?;
        let packet_size = pipe.max_packet_size();
        let request_length = max_length.div_ceil(packet_size) * packet_size;
        // nusb requires packet alignment. Keep any excess for the next bounded read.
        if request_length > TRANSFER_LIMIT {
            bail!("USB native read exceeds transfer bound")
        }
        pipe.submit(Buffer::new(request_length));
        let completion = pipe.next_complete().await;
        completion.status.context("USB bulk IN")?;
        let bytes = completion.buffer.to_vec();
        let count = bytes.len().min(max_length);
        self.buffered.extend(&bytes[count..]);
        Ok(bytes[..count].to_vec())
    }

    async fn release(&mut self) -> Result<()> {
        self.interface.take();
        self.device.take();
        Ok(())
    }
}

pub struct UsbInventoryPlan {
    connection: String,
    establishment: EstablishmentPlan,
    /// Transaction ids below this value belong to the establishment plan.
    establishment_transactions: u32,
    request: ActionInvocationRequest,
    triple: (u8, u8, u8),
}

impl UsbInventoryPlan {
    /// Prove the complete executable scope before opening the selected device.
    pub fn prepare(
        store: &ConfigStore,
        model: &str,
        connection: &str,
        max_bytes: usize,
    ) -> Result<Self> {
        if !(TRANSFER_LIMIT..=64 * 1024 * 1024).contains(&max_bytes) {
            bail!("USB max-frame-bytes must be between 65536 and 67108864")
        }
        let platform = match std::env::consts::OS {
            "linux" => Platform::Linux,
            "macos" => Platform::Macos,
            _ => bail!("native USB inventory is supported on Linux and macOS"),
        };
        let info = store
            .connections(platform)
            .into_iter()
            .find(|c| c.id == connection)
            .context("USB connection is unavailable on this platform or firmware")?;
        if info.kind != "usb"
            || !matches!(info.command_framing, Some(PtpFraming::Usb))
            || !matches!(
                info.session_ownership,
                Some(FfiSessionOwnership::InitiatorOwned)
            )
        {
            bail!(
                "USB inventory requires raw usb, USB framing, and initiatorOwned session ownership"
            )
        }
        let establishment = store
            .establishment(model.into(), connection.into(), vec![])
            .context("USB inventory requires a manufacturer-index establishment plan")?;
        if establishment.prerequisite.is_some()
            || !establishment.params.is_empty()
            || !establishment.post_exit_readiness.is_empty()
        {
            bail!("USB inventory does not support conditional or parameterized establishment")
        }
        let Some(Step::UsbClaim {
            class,
            subclass,
            protocol,
            opts,
        }) = establishment.steps.first()
        else {
            bail!("USB establishment must start with usbClaim")
        };
        if opts.tolerant || opts.retries != 0 {
            bail!("USB claim must not be tolerant or retried")
        }
        let triple = (*class, *subclass, *protocol);
        // Initial support is claim + OpenSession, optionally followed by GetDeviceInfo.
        // Each USB phase is one bulk IN read: OpenSession reads its response, and
        // GetDeviceInfo reads its data container and then its response container.
        let mut rest = &establishment.steps[1..];
        let mut establishment_transactions = 0u32;
        while let [Step::UsbBulkOut { data, opts }, tail @ ..] = rest {
            let StepValue::Literal { bytes } = data else {
                bail!("USB inventory establishment permits literal command writes only")
            };
            if opts.tolerant || opts.retries != 0 {
                bail!("USB establishment requires non-tolerant commands without retries")
            }
            let PtpIpPacket::OperationRequest(command) = decode(bytes)? else {
                bail!("USB establishment contains a non-command write")
            };
            let reads = match establishment_transactions {
                0 if command.code == 0x1002
                    && command.params.len() == 1
                    && command.params[0] != 0 =>
                {
                    1
                }
                1 if command.code == 0x1001 && command.params.is_empty() => 2,
                _ => {
                    bail!("USB establishment exceeds the OpenSession/GetDeviceInfo inventory scope")
                }
            };
            if command.transaction_id != establishment_transactions {
                bail!("USB establishment exceeds the OpenSession/GetDeviceInfo inventory scope")
            }
            if tail.len() < reads {
                bail!("USB establishment must read every phase of each command")
            }
            for step in &tail[..reads] {
                let Step::UsbBulkIn {
                    max_length, opts, ..
                } = step
                else {
                    bail!("USB establishment must read every phase of each command")
                };
                if opts.tolerant
                    || opts.retries != 0
                    || *max_length == 0
                    || *max_length as usize > TRANSFER_LIMIT
                {
                    bail!("USB establishment requires bounded, non-tolerant reads without retries")
                }
            }
            rest = &tail[reads..];
            establishment_transactions += 1;
        }
        if establishment_transactions == 0 || !rest.is_empty() {
            bail!("USB establishment must claim then open, with optional GetDeviceInfo")
        }
        let action = store
            .action(connection.into(), ActionVerb::ReadDeviceInfo)
            .context("USB connection has no readDeviceInfo action")?;
        let initiator = action
            .initiator
            .as_ref()
            .context("readDeviceInfo has no initiator binding")?;
        if !initiator.params.is_empty()
            || !matches!(initiator.steps.as_slice(),
            [EntryStep::SendOp { op: 0x1001, params, repeat: 1, tolerant: false, .. }] if params.is_empty())
        {
            bail!("USB readDeviceInfo must be exactly one parameter-free 0x1001 operation")
        }
        let request = prepare_action_request(
            store,
            connection,
            ActionVerb::ReadDeviceInfo,
            &action.mode,
            vec![],
        )?;
        Ok(Self {
            connection: connection.into(),
            establishment,
            establishment_transactions,
            request,
            triple,
        })
    }

    pub fn interface_triple(&self) -> (u8, u8, u8) {
        self.triple
    }
}

fn load_usb_store_inner(
    manifest: &Path,
    index: &Path,
    model: &str,
    manufacturer: Option<&Path>,
    overlays: &[PathBuf],
    require_canonical_match: bool,
) -> Result<Arc<ConfigStore>> {
    let index_yaml = std::fs::read_to_string(index).context("read manufacturer index")?;
    let refs = camera_protocol_ffi::index_model_refs(index_yaml.clone())?;
    let root = index
        .parent()
        .context("manufacturer index has no parent directory")?;
    let selected = refs
        .iter()
        .find(|entry| entry.id == model)
        .context("model is absent from manufacturer index")?;
    if require_canonical_match
        && std::fs::canonicalize(root.join(&selected.manifest_path))?
            != std::fs::canonicalize(manifest)?
    {
        bail!("--manifest does not match the selected manufacturer-index model")
    }
    let overlay_yaml = overlays
        .iter()
        .map(std::fs::read_to_string)
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut bodies = Vec::new();
    for entry in refs {
        let mut body = if entry.id == model && !require_canonical_match {
            std::fs::read_to_string(manifest)
                .with_context(|| format!("read USB session manifest {}", manifest.display()))?
        } else {
            std::fs::read_to_string(root.join(entry.manifest_path))?
        };
        if entry.id == model && !overlay_yaml.is_empty() {
            let overlay_refs = overlay_yaml.iter().map(String::as_str).collect::<Vec<_>>();
            body = serde_yaml::to_string(&camera_config::CameraManifest::from_tiers(
                &body,
                &overlay_refs,
            )?)?;
        }
        bodies.push(camera_protocol_ffi::KeyValue {
            key: entry.id,
            value: body,
        });
    }
    let store = if let Some(manufacturer) = manufacturer {
        ConfigStore::from_manufacturer_index_with_defaults(
            index_yaml,
            std::fs::read_to_string(manufacturer)?,
            bodies,
        )?
    } else {
        ConfigStore::from_manufacturer_index(index_yaml, bodies)?
    };
    store
        .model_store(model.into())
        .context("selected USB model store is unavailable")
}

/// Load the index registry while retaining the explicit body/model selection.
pub fn load_usb_store(
    manifest: &Path,
    index: &Path,
    model: &str,
    manufacturer: Option<&Path>,
    overlays: &[PathBuf],
) -> Result<Arc<ConfigStore>> {
    load_usb_store_inner(manifest, index, model, manufacturer, overlays, true)
}

/// Load a USB model store using an explicit caller-provided body manifest path
/// (which may be a probe or custom mapping manifest outside the index tree)
/// alongside the manufacturer index's family establishment contract.
pub fn load_usb_session_store(
    manifest: &Path,
    index: &Path,
    model: &str,
    manufacturer: Option<&Path>,
    overlays: &[PathBuf],
) -> Result<Arc<ConfigStore>> {
    load_usb_store_inner(manifest, index, model, manufacturer, overlays, false)
}

/// Prepared manifest-driven plan for a general raw USB PTP session.
pub struct UsbSessionPlan {
    connection: String,
    establishment: EstablishmentPlan,
    triple: (u8, u8, u8),
}

impl UsbSessionPlan {
    /// Validate that the selected manifest connection declares raw USB framing,
    /// initiator-owned session lifecycle, and a usbClaim establishment plan.
    pub fn prepare(
        store: &ConfigStore,
        model: &str,
        connection: &str,
        max_bytes: usize,
    ) -> Result<Self> {
        if !(TRANSFER_LIMIT..=64 * 1024 * 1024).contains(&max_bytes) {
            bail!("USB max-frame-bytes must be between 65536 and 67108864")
        }
        let platform = match std::env::consts::OS {
            "linux" => Platform::Linux,
            "macos" => Platform::Macos,
            _ => bail!("native USB sessions are supported on Linux and macOS"),
        };
        let info = store
            .connections(platform)
            .into_iter()
            .find(|c| c.id == connection)
            .context("USB connection is unavailable on this platform or firmware")?;
        if info.kind != "usb"
            || !matches!(info.command_framing, Some(PtpFraming::Usb))
            || !matches!(
                info.session_ownership,
                Some(FfiSessionOwnership::InitiatorOwned)
            )
        {
            bail!(
                "USB session requires kind 'usb', USB framing, and initiatorOwned session ownership"
            )
        }
        let establishment = store
            .establishment(model.into(), connection.into(), vec![])
            .context("USB session requires a manufacturer-index establishment plan")?;
        if establishment.prerequisite.is_some()
            || !establishment.params.is_empty()
            || !establishment.post_exit_readiness.is_empty()
        {
            bail!("USB session does not support conditional or parameterized establishment")
        }
        let Some(Step::UsbClaim {
            class,
            subclass,
            protocol,
            opts,
        }) = establishment.steps.first()
        else {
            bail!("USB establishment must start with usbClaim")
        };
        if opts.tolerant || opts.retries != 0 {
            bail!("USB claim must not be tolerant or retried")
        }
        let triple = (*class, *subclass, *protocol);
        Ok(Self {
            connection: connection.into(),
            establishment,
            triple,
        })
    }

    pub fn interface_triple(&self) -> (u8, u8, u8) {
        self.triple
    }
}

struct UsbSessionState {
    claimed: bool,
    session_open: bool,
    released: bool,
    next_transaction: u32,
    pending_open_tid: Option<u32>,
    partial: Vec<u8>,
    frames: VecDeque<Vec<u8>>,
    cleanup_failure: Option<String>,
}

/// General manifest-driven raw USB PTP session transport supporting arbitrary
/// commands, data-out writes, multi-container reads, and streaming downloads.
pub struct UsbSessionTransport {
    io: Mutex<Box<dyn UsbInventoryIo>>,
    selection: UsbSelection,
    connection: String,
    timeout: Duration,
    max_bytes: usize,
    trace: Arc<TraceWriter>,
    poisoned: AtomicBool,
    cleanup_lock: Mutex<()>,
    state: Mutex<UsbSessionState>,
}

impl UsbSessionTransport {
    pub fn new(
        io: Box<dyn UsbInventoryIo>,
        plan: &UsbSessionPlan,
        timeout: Duration,
        max_bytes: usize,
        trace: Arc<TraceWriter>,
    ) -> Result<Arc<Self>> {
        if !(TRANSFER_LIMIT..=64 * 1024 * 1024).contains(&max_bytes) {
            bail!("USB max-frame-bytes must be between 65536 and 67108864")
        }
        if timeout.is_zero() {
            bail!("USB transfer timeout must be positive")
        }
        let selection = select_usb_interface(io.descriptors(), plan.triple)?;
        Ok(Arc::new(Self {
            io: Mutex::new(io),
            selection,
            connection: plan.connection.clone(),
            timeout,
            max_bytes,
            trace,
            poisoned: AtomicBool::new(false),
            cleanup_lock: Mutex::new(()),
            state: Mutex::new(UsbSessionState {
                claimed: false,
                session_open: false,
                released: false,
                next_transaction: 1,
                pending_open_tid: None,
                partial: Vec::new(),
                frames: VecDeque::new(),
                cleanup_failure: None,
            }),
        }))
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    fn mark_poisoned(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    async fn write_bulk_out(&self, bytes: &[u8]) -> Result<()> {
        let mut io = self.io.lock().await;
        for chunk in bytes.chunks(TRANSFER_LIMIT) {
            let result =
                tokio::time::timeout(self.timeout, io.write(self.selection.bulk_out, chunk))
                    .await
                    .context("USB bulk OUT timed out")
                    .and_then(|res| res);
            let count = match result {
                Ok(count) => count,
                Err(error) => {
                    self.mark_poisoned();
                    return Err(error);
                }
            };
            if count != chunk.len() {
                self.mark_poisoned();
                bail!("USB bulk OUT was short ({count}/{})", chunk.len())
            }
        }
        self.trace.wire("tx", "usb-bulk-out", bytes)?;
        self.trace.ptp_frame("tx", PtpFraming::Usb, bytes)?;
        Ok(())
    }

    async fn read_bulk_in_once(&self, max_length: usize) -> Result<Vec<u8>> {
        let bound = max_length.clamp(1, TRANSFER_LIMIT);
        let mut io = self.io.lock().await;
        let result = tokio::time::timeout(self.timeout, io.read(self.selection.bulk_in, bound))
            .await
            .context("USB bulk IN timed out")
            .and_then(|res| res);
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(error) => {
                self.mark_poisoned();
                return Err(error);
            }
        };
        if bytes.len() > bound {
            self.mark_poisoned();
            bail!("USB adapter exceeded its read bound")
        }
        if !bytes.is_empty() {
            self.trace.wire("rx", "usb-bulk-in", &bytes)?;
        }
        Ok(bytes)
    }

    async fn close_session_inner(&self) -> Result<()> {
        let tid = {
            let mut state = self.state.lock().await;
            if !state.session_open || self.is_poisoned() {
                return Ok(());
            }
            if !state.partial.is_empty() || !state.frames.is_empty() {
                self.mark_poisoned();
                bail!("USB session could not be closed because the command stream is not synchronized")
            }
            let tid = state.next_transaction;
            state.next_transaction = tid.checked_add(1).context("USB transaction ID exhausted")?;
            tid
        };
        let frame = encode_command(0x1003, tid, vec![])?;
        self.write_bulk_out(&frame).await?;
        let resp_frame = self
            .next_command_frame()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let packet = decode(&resp_frame)?;
        if let PtpIpPacket::OperationResponse(resp) = packet {
            if resp.transaction_id != tid {
                self.mark_poisoned();
                bail!(
                    "USB CloseSession response transaction ID {} did not match request {}",
                    resp.transaction_id,
                    tid
                )
            }
            if resp.code == 0x2001 {
                let mut state = self.state.lock().await;
                state.session_open = false;
                self.trace
                    .session("closed", json!({"connection": self.connection}))?;
                return Ok(());
            }
            bail!("USB CloseSession returned 0x{:04x}", resp.code)
        }
        bail!("USB CloseSession received unexpected container")
    }

    pub async fn cleanup(&self) -> Result<()> {
        let _guard = self.cleanup_lock.lock().await;
        {
            let state = self.state.lock().await;
            if state.released {
                return if let Some(failure) = &state.cleanup_failure {
                    Err(anyhow::anyhow!(failure.clone()))
                } else {
                    Ok(())
                };
            }
        }
        let close = self.close_session_inner().await;
        let mut state = self.state.lock().await;
        let mut io = self.io.lock().await;
        let release = tokio::time::timeout(self.timeout, io.release())
            .await
            .context("USB release timed out")
            .and_then(|res| res);
        state.claimed = false;
        state.session_open = false;
        state.released = true;
        let result = close.and(release);
        state.cleanup_failure = result.as_ref().err().map(ToString::to_string);
        result
    }
}

#[async_trait]
impl UsbExecutorTransport for UsbSessionTransport {
    async fn claim_interface(
        &self,
        class: u8,
        subclass: u8,
        protocol: u8,
    ) -> Result<(), UsbTransportError> {
        let mut state = self.state.lock().await;
        if state.claimed || state.released || self.is_poisoned() {
            return Err(usb_error(
                "USB interface cannot be claimed in current state",
            ));
        }
        let mut io = self.io.lock().await;
        let selection = select_usb_interface(io.descriptors(), (class, subclass, protocol))
            .map_err(usb_error)?;
        if selection != self.selection {
            return Err(usb_error("USB interface selection changed during claim"));
        }
        tokio::time::timeout(self.timeout, io.claim(&self.selection))
            .await
            .context("USB claim timed out")
            .map_err(usb_error)?
            .map_err(usb_error)?;
        state.claimed = true;
        self.trace.begin_ptp_session().map_err(usb_error)?;
        Ok(())
    }

    async fn bulk_out(&self, bytes: Vec<u8>) -> Result<(), UsbTransportError> {
        let open_tid = {
            let mut state = self.state.lock().await;
            if !state.claimed || self.is_poisoned() {
                return Err(usb_error("USB session is not usable"));
            }
            if let Ok(PtpIpPacket::OperationRequest(cmd)) = decode(&bytes) {
                let next = cmd
                    .transaction_id
                    .checked_add(1)
                    .ok_or_else(|| usb_error("USB transaction ID exhausted"))?;
                if next > state.next_transaction {
                    state.next_transaction = next;
                }
                if cmd.code == 0x1002 {
                    Some(cmd.transaction_id)
                } else {
                    None
                }
            } else {
                None
            }
        };
        self.write_bulk_out(&bytes).await.map_err(usb_error)?;
        if let Some(tid) = open_tid {
            self.state.lock().await.pending_open_tid = Some(tid);
        }
        Ok(())
    }

    async fn bulk_in(&self, max_length: u32) -> Result<Vec<u8>, UsbTransportError> {
        if max_length == 0 || max_length as usize > TRANSFER_LIMIT {
            return Err(usb_error("USB read exceeds transfer bound"));
        }
        let max_length = max_length as usize;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            {
                let mut state = self.state.lock().await;
                if !state.claimed || self.is_poisoned() {
                    return Err(usb_error("USB session is not usable"));
                }
                if let Some(frame) = state.frames.pop_front() {
                    if frame.len() > max_length {
                        self.mark_poisoned();
                        return Err(usb_error(
                            "USB establishment container exceeds its read bound",
                        ));
                    }
                    return Ok(frame);
                }
            }
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| {
                    self.mark_poisoned();
                    usb_error("USB establishment read timed out")
                })?;
            let bytes = tokio::time::timeout(remaining, self.read_bulk_in_once(max_length))
                .await
                .map_err(|_| {
                    self.mark_poisoned();
                    usb_error("USB establishment read timed out")
                })?
                .map_err(usb_error)?;
            if bytes.is_empty() {
                continue;
            }
            let mut state = self.state.lock().await;
            state.partial.extend_from_slice(&bytes);
            while state.partial.len() >= 4 {
                let length = u32::from_le_bytes(state.partial[..4].try_into().unwrap()) as usize;
                if length < HEADER_LENGTH || length > self.max_bytes {
                    self.mark_poisoned();
                    return Err(usb_error(format!(
                        "USB establishment container length {length} outside bound"
                    )));
                }
                if state.partial.len() < length {
                    break;
                }
                let frame = state.partial.drain(..length).collect::<Vec<_>>();
                if let Ok(PtpIpPacket::OperationResponse(resp)) = decode(&frame) {
                    if state.pending_open_tid == Some(resp.transaction_id) {
                        state.pending_open_tid = None;
                        if matches!(resp.code, 0x2001 | 0x201e) {
                            state.session_open = true;
                            self.trace
                                .session(
                                    "opened",
                                    json!({
                                        "connection": self.connection,
                                        "reused": resp.code == 0x201e,
                                    }),
                                )
                                .map_err(usb_error)?;
                        }
                    }
                }
                self.trace
                    .ptp_frame("rx", PtpFraming::Usb, &frame)
                    .map_err(usb_error)?;
                state.frames.push_back(frame);
            }
        }
    }

    async fn next_interrupt_event(&self) -> Result<Vec<u8>, UsbTransportError> {
        Err(usb_error(
            "USB interrupt event endpoint is not read during establishment",
        ))
    }

    async fn release_and_close(&self) -> Result<(), UsbTransportError> {
        self.cleanup().await.map_err(usb_error)
    }

    async fn sleep(&self, ms: u32) -> Result<(), UsbTransportError> {
        tokio::time::sleep(Duration::from_millis(ms.into())).await;
        Ok(())
    }
}

#[async_trait]
impl PtpExecutorTransport for UsbSessionTransport {
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        let mut state = self.state.lock().await;
        if self.is_poisoned() || !state.session_open {
            return Err(ptp_error("USB session is not open"));
        }
        let tid = state.next_transaction;
        state.next_transaction = tid
            .checked_add(1)
            .ok_or_else(|| ptp_error("USB transaction ID exhausted"))?;
        Ok(tid)
    }

    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        {
            let state = self.state.lock().await;
            if !state.claimed || self.is_poisoned() {
                return Err(ptp_error("USB session is not usable"));
            }
        }
        self.write_bulk_out(&frame).await.map_err(ptp_error)
    }

    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            {
                let mut state = self.state.lock().await;
                if self.is_poisoned() || !state.claimed {
                    return Err(ptp_error("USB session is not usable"));
                }
                if let Some(frame) = state.frames.pop_front() {
                    return Ok(frame);
                }
                if state.partial.len() >= 4 {
                    let length =
                        u32::from_le_bytes(state.partial[..4].try_into().unwrap()) as usize;
                    if length < HEADER_LENGTH || length > self.max_bytes {
                        self.mark_poisoned();
                        return Err(ptp_error(format!(
                            "USB container length {length} outside bound {}",
                            self.max_bytes
                        )));
                    }
                    if state.partial.len() >= length {
                        let frame = state.partial.drain(..length).collect::<Vec<_>>();
                        self.trace
                            .ptp_frame("rx", PtpFraming::Usb, &frame)
                            .map_err(ptp_error)?;
                        return Ok(frame);
                    }
                }
            }
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| {
                    self.mark_poisoned();
                    ptp_error("USB container read timed out")
                })?;
            let chunk = tokio::time::timeout(remaining, self.read_bulk_in_once(TRANSFER_LIMIT))
                .await
                .map_err(|_| {
                    self.mark_poisoned();
                    ptp_error("USB container read timed out")
                })?
                .map_err(ptp_error)?;
            if chunk.is_empty() {
                continue;
            }
            self.state.lock().await.partial.extend_from_slice(&chunk);
        }
    }

    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        Err(ptp_error(
            "USB session transport does not await auxiliary event sockets",
        ))
    }

    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Err(ptp_error(
            "USB session transport has no auxiliary TCP channels",
        ))
    }

    async fn close_command_channel(
        &self,
        _frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        self.cleanup().await.map_err(ptp_error)
    }

    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        Err(ptp_error(
            "USB session transport does not reopen mid-session",
        ))
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        tokio::time::sleep(Duration::from_millis(ms.into())).await;
        Ok(())
    }
}

#[async_trait]
impl PtpStreamingTransport for UsbSessionTransport {
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        PtpExecutorTransport::reserve_transaction_id(self).await
    }

    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        PtpExecutorTransport::send_command_frame(self, frame).await
    }

    async fn receive_command_bytes(&self, max_bytes: u32) -> Result<Vec<u8>, PtpTransportError> {
        if max_bytes == 0 {
            return Err(ptp_error("USB streaming read requested zero bytes"));
        }
        {
            let mut state = self.state.lock().await;
            if self.is_poisoned() || !state.claimed {
                return Err(ptp_error("USB session is not usable"));
            }
            if let Some(mut frame) = state.frames.pop_front() {
                let count = (max_bytes as usize).min(frame.len());
                let tail = frame.split_off(count);
                if !tail.is_empty() {
                    state.frames.push_front(tail);
                }
                return Ok(frame);
            }
            if !state.partial.is_empty() {
                let count = (max_bytes as usize).min(state.partial.len());
                return Ok(state.partial.drain(..count).collect());
            }
        }
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| {
                    self.mark_poisoned();
                    ptp_error("USB streaming read timed out")
                })?;
            let chunk = tokio::time::timeout(
                remaining,
                self.read_bulk_in_once((max_bytes as usize).min(TRANSFER_LIMIT)),
            )
            .await
            .map_err(|_| {
                self.mark_poisoned();
                ptp_error("USB streaming read timed out")
            })?
            .map_err(ptp_error)?;
            if chunk.is_empty() {
                continue;
            }
            return Ok(chunk);
        }
    }

    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        PtpExecutorTransport::sleep(self, ms).await
    }

    fn invalidate_command_session(&self, reason: String) {
        self.mark_poisoned();
        let _ = self.trace.session("poisoned", json!({ "reason": reason }));
    }
}

/// `SessionLifecycle` backed by a manifest-driven raw USB PTP transport.
pub struct UsbSessionLifecycle {
    store: Arc<ConfigStore>,
    plan: UsbSessionPlan,
    transport: Arc<UsbSessionTransport>,
    trace: Arc<TraceWriter>,
}

impl UsbSessionLifecycle {
    pub fn new(
        store: Arc<ConfigStore>,
        plan: UsbSessionPlan,
        transport: Arc<UsbSessionTransport>,
        trace: Arc<TraceWriter>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            plan,
            transport,
            trace,
        })
    }
}

#[async_trait]
impl SessionLifecycle for UsbSessionLifecycle {
    fn executor_transport(&self) -> Arc<dyn PtpExecutorTransport> {
        self.transport.clone()
    }

    fn streaming_transport(&self) -> Arc<dyn PtpStreamingTransport> {
        self.transport.clone()
    }

    async fn open_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        if self.transport.state.lock().await.session_open {
            return Ok(PtpSessionOpenResult {
                transaction_id: 0,
                response_code: 0x2001,
                response_params: vec![],
            });
        }
        let observer = Arc::new(UsbTraceObserver(Arc::clone(&self.trace)));
        run_usb_establishment(
            Arc::clone(&self.store),
            self.plan.establishment.plan_handle.clone(),
            self.transport.clone(),
            observer.clone(),
            observer,
            vec![],
            vec![],
            vec![],
        )
        .await
        .map_err(ptp_error)?;
        let state = self.transport.state.lock().await;
        if !state.session_open {
            return Err(ptp_error(
                "USB establishment did not open a PTP session (OpenSession OK absent)",
            ));
        }
        drop(state);
        Ok(PtpSessionOpenResult {
            transaction_id: 0,
            response_code: 0x2001,
            response_params: vec![],
        })
    }

    async fn confirm_live_view_frame(&self) -> Result<usize, PtpTransportError> {
        Err(ptp_error(
            "USB session lifecycle has no auxiliary live-view push socket",
        ))
    }

    async fn hold_command_session(
        &self,
        duration: Duration,
    ) -> Result<IdleObservation, PtpTransportError> {
        tokio::time::sleep(duration).await;
        Ok(IdleObservation {
            end: IdleEnd::DurationElapsed,
            buffered_bytes: None,
            peer_frame: None,
            error: None,
        })
    }

    async fn endpoint_accepts_tcp(&self) -> bool {
        false
    }

    async fn open_command_session_after_handoff(
        &self,
        _deadline: std::time::Instant,
    ) -> Result<PtpSessionOpenResult, PtpTransportError> {
        Err(ptp_error(
            "USB session lifecycle does not support TCP handoff",
        ))
    }

    async fn close_session_if_open(&self) -> Result<(), PtpTransportError> {
        self.transport.cleanup().await.map_err(ptp_error)
    }
}

/// Reject output aliases before creating artifacts or claiming the interface.
pub fn validate_usb_artifact_paths(
    inputs: &[PathBuf],
    output_dir: &Path,
    trace: &str,
    observation: &Path,
) -> Result<()> {
    let resolve = |path: &Path| -> Result<PathBuf> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        if absolute.exists() {
            return Ok(std::fs::canonicalize(absolute)?);
        }
        let parent = absolute.parent().context("artifact has no parent")?;
        Ok(std::fs::canonicalize(parent)?
            .join(absolute.file_name().context("artifact has no file name")?))
    };
    if output_dir.exists() || observation.exists() || (trace != "-" && Path::new(trace).exists()) {
        bail!("USB inventory requires new output, trace, and observation paths")
    }
    let output = resolve(output_dir)?;
    let observation = resolve(observation)?;
    let trace = if trace == "-" {
        None
    } else {
        Some(resolve(Path::new(trace))?)
    };
    let inputs = inputs
        .iter()
        .map(|path| resolve(path))
        .collect::<Result<Vec<_>>>()?;
    if observation.starts_with(&output)
        || inputs
            .iter()
            .any(|input| input.starts_with(&output) || *input == observation)
        || trace.as_ref().is_some_and(|trace| {
            trace.starts_with(&output) || *trace == observation || inputs.contains(trace)
        })
    {
        bail!("USB inventory artifact paths overlap an input or reserved output")
    }
    Ok(())
}

struct Pending {
    operation: u16,
    transaction: u32,
    had_data: bool,
}

#[derive(Default)]
struct ProtocolState {
    claimed: bool,
    released: bool,
    cleanup_failure: Option<String>,
    session_open: bool,
    next_transaction: u32,
    pending: Option<Pending>,
    partial: Vec<u8>,
    frames: VecDeque<Vec<u8>>,
    inventory_payloads: Vec<(u32, Vec<u8>)>,
    failure: Option<String>,
}

pub struct UsbInventoryTransport {
    io: Mutex<Box<dyn UsbInventoryIo>>,
    state: Mutex<ProtocolState>,
    selection: UsbSelection,
    triple: (u8, u8, u8),
    connection: String,
    timeout: Duration,
    max_bytes: usize,
    trace: Arc<TraceWriter>,
}

impl UsbInventoryTransport {
    pub fn new(
        io: Box<dyn UsbInventoryIo>,
        plan: &UsbInventoryPlan,
        timeout: Duration,
        max_bytes: usize,
        trace: Arc<TraceWriter>,
    ) -> Result<Arc<Self>> {
        if !(TRANSFER_LIMIT..=64 * 1024 * 1024).contains(&max_bytes) {
            bail!("USB max-frame-bytes must be between 65536 and 67108864")
        }
        if timeout.is_zero() {
            bail!("USB transfer timeout must be positive")
        }
        let selection = select_usb_interface(io.descriptors(), plan.triple)?;
        Ok(Arc::new(Self {
            io: Mutex::new(io),
            state: Mutex::new(ProtocolState::default()),
            selection,
            triple: plan.triple,
            connection: plan.connection.clone(),
            timeout,
            max_bytes,
            trace,
        }))
    }

    async fn write_command(&self, bytes: Vec<u8>) -> Result<()> {
        let mut state = self.state.lock().await;
        if !state.claimed {
            bail!("USB interface is not claimed")
        }
        if state.failure.is_some()
            || state.pending.is_some()
            || !state.partial.is_empty()
            || !state.frames.is_empty()
        {
            bail!("USB command stream is not synchronized")
        }
        let PtpIpPacket::OperationRequest(command) = decode(&bytes)? else {
            bail!("USB inventory accepts command containers only")
        };
        let allowed = match command.code {
            0x1002 => !state.session_open && command.params.len() == 1 && command.params[0] != 0,
            0x1001 | 0x1003 => state.session_open && command.params.is_empty(),
            _ => false,
        };
        if !allowed || command.transaction_id != state.next_transaction {
            bail!("USB operation or transaction is outside the inventory sequence")
        }
        // Reserve before I/O. A partial write cannot authorize replay of the same transaction.
        state.next_transaction = state
            .next_transaction
            .checked_add(1)
            .context("USB transaction ID exhausted")?;
        state.pending = Some(Pending {
            operation: command.code,
            transaction: command.transaction_id,
            had_data: false,
        });
        let mut io = self.io.lock().await;
        let count = tokio::time::timeout(self.timeout, io.write(self.selection.bulk_out, &bytes))
            .await
            .context("USB bulk OUT timed out")??;
        if count != bytes.len() {
            bail!("USB bulk OUT was short ({count}/{})", bytes.len())
        }
        self.trace.wire("tx", "usb-bulk-out", &bytes)?;
        self.trace.ptp_frame("tx", PtpFraming::Usb, &bytes)?;
        Ok(())
    }

    async fn read_transfer(&self, max_length: usize, queue: bool) -> Result<Vec<u8>> {
        let result = self.read_transfer_inner(max_length, queue).await;
        if let Err(error) = &result {
            self.state.lock().await.failure = Some(error.to_string());
        }
        result
    }

    async fn read_transfer_inner(&self, max_length: usize, queue: bool) -> Result<Vec<u8>> {
        let mut state = self.state.lock().await;
        if !state.claimed {
            bail!("USB interface is not claimed")
        }
        let mut io = self.io.lock().await;
        let bytes = tokio::time::timeout(self.timeout, io.read(self.selection.bulk_in, max_length))
            .await
            .context("USB bulk IN timed out")??;
        if bytes.len() > max_length {
            bail!("USB adapter exceeded its read bound")
        }
        self.trace.wire("rx", "usb-bulk-in", &bytes)?;
        state.partial.extend_from_slice(&bytes);
        loop {
            if state.partial.len() < 4 {
                break;
            }
            let length = u32::from_le_bytes(state.partial[..4].try_into().unwrap()) as usize;
            if length < HEADER_LENGTH || length > self.max_bytes {
                bail!("USB container length {length} is outside the configured bound")
            }
            if state.partial.len() < length {
                break;
            }
            let frame = state.partial.drain(..length).collect::<Vec<_>>();
            self.accept_frame(&mut state, &frame)?;
            if queue {
                state.frames.push_back(frame);
            }
        }
        Ok(bytes)
    }

    fn accept_frame(&self, state: &mut ProtocolState, frame: &[u8]) -> Result<()> {
        let packet = decode(frame)?;
        let pending = state
            .pending
            .as_mut()
            .context("unsolicited USB command container")?;
        match &packet {
            PtpIpPacket::Data(data)
                if pending.operation == 0x1001 && data.transaction_id == pending.transaction =>
            {
                if pending.had_data
                    || u16::from_le_bytes(frame[6..8].try_into().unwrap()) != pending.operation
                {
                    bail!("USB DeviceInfo data container is duplicated or has the wrong operation")
                }
                pending.had_data = true;
                state
                    .inventory_payloads
                    .push((data.transaction_id, data.payload.clone()));
            }
            PtpIpPacket::OperationResponse(response)
                if response.transaction_id == pending.transaction =>
            {
                let pending = state.pending.take().unwrap();
                if response.code == 0x2001 {
                    match pending.operation {
                        0x1002 => {
                            state.session_open = true;
                            self.trace
                                .session("opened", json!({"connection": self.connection}))?;
                        }
                        0x1003 => {
                            state.session_open = false;
                            self.trace
                                .session("closed", json!({"connection": self.connection}))?;
                        }
                        0x1001 => {}
                        _ => unreachable!(),
                    }
                }
            }
            _ => bail!("USB response does not match the pending operation and transaction"),
        }
        self.trace.ptp_frame("rx", PtpFraming::Usb, frame)?;
        Ok(())
    }

    /// The plan itself must read every container it caused. Draining here would
    /// hide a plan that leaves a response queued for the next transaction.
    async fn finish_establishment(&self) -> Result<()> {
        let state = self.state.lock().await;
        if state.pending.is_some() || !state.partial.is_empty() || !state.frames.is_empty() {
            bail!("USB establishment plan ended before reading every container of its transactions")
        }
        if !state.session_open {
            bail!("USB OpenSession did not return OK; no session ownership acquired")
        }
        Ok(())
    }

    async fn close_session(&self) -> Result<()> {
        let state = self.state.lock().await;
        if !state.session_open {
            return Ok(());
        }
        if state.pending.is_some()
            || !state.partial.is_empty()
            || !state.frames.is_empty()
            || state.failure.is_some()
        {
            bail!("USB session could not be closed because the command stream is not synchronized")
        }
        let transaction_id = state.next_transaction;
        drop(state);
        self.write_command(encode_command(0x1003, transaction_id, vec![])?)
            .await?;
        tokio::time::timeout(self.timeout, async {
            loop {
                if self.state.lock().await.pending.is_none() {
                    break;
                }
                self.read_transfer(TRANSFER_LIMIT, false).await?;
            }
            if self.state.lock().await.session_open {
                bail!("USB CloseSession did not return OK")
            }
            Ok(())
        })
        .await
        .context("USB CloseSession timed out")?
    }

    async fn cleanup(&self) -> Result<()> {
        {
            let state = self.state.lock().await;
            if state.released {
                return if let Some(failure) = &state.cleanup_failure {
                    Err(anyhow::anyhow!(failure.clone()))
                } else {
                    Ok(())
                };
            }
        }
        let close = self.close_session().await;
        let mut state = self.state.lock().await;
        let mut io = self.io.lock().await;
        let release = io.release().await;
        state.claimed = false;
        state.released = true;
        let result = close.and(release);
        state.cleanup_failure = result.as_ref().err().map(ToString::to_string);
        result
    }
}

#[async_trait]
impl UsbExecutorTransport for UsbInventoryTransport {
    async fn claim_interface(
        &self,
        class: u8,
        subclass: u8,
        protocol: u8,
    ) -> Result<(), UsbTransportError> {
        if (class, subclass, protocol) != self.triple {
            return Err(usb_error("USB claim differs from preflight"));
        }
        let mut state = self.state.lock().await;
        if state.claimed {
            return Err(usb_error("USB interface already claimed"));
        }
        let mut io = self.io.lock().await;
        tokio::time::timeout(self.timeout, io.claim(&self.selection))
            .await
            .context("USB claim timed out")
            .map_err(usb_error)?
            .map_err(usb_error)?;
        state.claimed = true;
        self.trace.begin_ptp_session().map_err(usb_error)?;
        Ok(())
    }
    async fn bulk_out(&self, bytes: Vec<u8>) -> Result<(), UsbTransportError> {
        self.write_command(bytes).await.map_err(usb_error)
    }
    async fn bulk_in(&self, max_length: u32) -> Result<Vec<u8>, UsbTransportError> {
        if max_length == 0 || max_length as usize > TRANSFER_LIMIT {
            return Err(usb_error("USB read exceeds transfer bound"));
        }
        let max_length = max_length as usize;
        // One call yields one container: each USB phase is its own bulk transfer.
        // Containers that arrive together stay queued for the plan's next read.
        let result = tokio::time::timeout(self.timeout, async {
            loop {
                let frame = self.state.lock().await.frames.pop_front();
                let Some(frame) = frame else {
                    self.read_transfer(max_length, true).await?;
                    continue;
                };
                if frame.len() > max_length {
                    bail!("USB establishment container exceeds its read bound")
                }
                if let PtpIpPacket::OperationResponse(response) = decode(&frame)? {
                    if response.code != 0x2001 {
                        bail!(
                            "USB establishment returned non-OK response {:#06x}",
                            response.code
                        )
                    }
                }
                return Ok(frame);
            }
        })
        .await
        .context("USB establishment read timed out")
        .and_then(|value| value);
        result.map_err(usb_error)
    }
    async fn next_interrupt_event(&self) -> Result<Vec<u8>, UsbTransportError> {
        Err(usb_error("USB inventory does not consume interrupt events"))
    }
    async fn release_and_close(&self) -> Result<(), UsbTransportError> {
        self.cleanup().await.map_err(usb_error)
    }
    async fn sleep(&self, ms: u32) -> Result<(), UsbTransportError> {
        tokio::time::sleep(Duration::from_millis(ms.into())).await;
        Ok(())
    }
}

#[async_trait]
impl PtpExecutorTransport for UsbInventoryTransport {
    async fn reserve_transaction_id(&self) -> Result<u32, PtpTransportError> {
        Ok(self.state.lock().await.next_transaction)
    }
    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), PtpTransportError> {
        self.write_command(frame).await.map_err(ptp_error)
    }
    async fn next_command_frame(&self) -> Result<Vec<u8>, PtpTransportError> {
        let result = tokio::time::timeout(self.timeout, async {
            loop {
                if let Some(frame) = self.state.lock().await.frames.pop_front() {
                    return Ok(frame);
                }
                self.read_transfer(TRANSFER_LIMIT, true).await?;
            }
        })
        .await
        .context("USB container read timed out")
        .and_then(|value| value);
        if let Err(error) = &result {
            self.state.lock().await.failure = Some(error.to_string());
        }
        result.map_err(ptp_error)
    }
    async fn next_event_frame(&self, _event_code: u16) -> Result<Vec<u8>, PtpTransportError> {
        Err(ptp_error("USB inventory does not consume events"))
    }
    async fn open_channel(&self, _role: SocketRole) -> Result<(), PtpTransportError> {
        Err(ptp_error("USB inventory has no auxiliary channels"))
    }
    async fn close_command_channel(
        &self,
        _frame: Option<Vec<u8>>,
    ) -> Result<(), PtpTransportError> {
        Err(ptp_error(
            "USB inventory cannot close from a manifest action",
        ))
    }
    async fn reopen_command_session(&self) -> Result<PtpSessionOpenResult, PtpTransportError> {
        Err(ptp_error("USB inventory does not reopen sessions"))
    }
    async fn sleep(&self, ms: u32) -> Result<(), PtpTransportError> {
        tokio::time::sleep(Duration::from_millis(ms.into())).await;
        Ok(())
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbInventoryReport {
    pub schema: String,
    pub selection: UsbSelection,
    pub device_info_payload: PathBuf,
    pub payload: PayloadMetadata,
    pub standard_version: u16,
    pub vendor_extension_id: u32,
    pub vendor_extension_version: u16,
    pub vendor_extension_desc: String,
    pub functional_mode: u16,
    pub operations_supported: Vec<u16>,
    pub events_supported: Vec<u16>,
    pub device_properties_supported: Vec<u16>,
    pub capture_formats: Vec<u16>,
    pub image_formats: Vec<u16>,
    pub manufacturer: String,
    pub model: String,
    pub device_version: String,
    pub serial_number: String,
}

/// Run the restricted inventory sequence, always attempting session cleanup and release.
pub async fn run_usb_inventory(
    plan: UsbInventoryPlan,
    store: Arc<ConfigStore>,
    transport: Arc<UsbInventoryTransport>,
    trace: Arc<TraceWriter>,
    output_dir: &Path,
) -> Result<UsbInventoryReport> {
    if output_dir.exists() {
        bail!(
            "USB inventory output directory already exists: {}",
            output_dir.display()
        )
    }
    std::fs::create_dir(output_dir).context("create USB inventory output directory")?;
    let action_transaction = plan.establishment_transactions;
    let observer = Arc::new(UsbTraceObserver(Arc::clone(&trace)));
    let result = async {
        run_usb_establishment(
            Arc::clone(&store),
            plan.establishment.plan_handle,
            transport.clone(),
            observer.clone(),
            observer.clone(),
            vec![],
            vec![],
            vec![],
        )
        .await
        .map_err(crate::into_usb_anyhow)?;
        transport.finish_establishment().await?;
        let outcome = run_initiator_action(
            Arc::clone(&store),
            plan.request,
            transport.clone(),
            observer.clone(),
            observer,
        )
        .await
        .map_err(crate::into_ptp_anyhow)?;
        let [output] = outcome.outputs.as_slice() else {
            bail!("readDeviceInfo did not produce exactly one retained payload")
        };
        let payload_path = PathBuf::from("device-info.bin");
        std::fs::write(output_dir.join(&payload_path), &output.payload)
            .context("retain DeviceInfo payload")?;
        // Decode only after retaining the complete wire payload, including malformed datasets.
        let info = DeviceInfo::decode(&output.payload)
            .context("decode complete USB DeviceInfo dataset")?;
        let mut metadata = PayloadMetadataBuilder::new();
        metadata.update(&output.payload);
        Ok(UsbInventoryReport {
            schema: "camera-initiator-usb-inventory/v1".into(),
            selection: transport.selection.clone(),
            device_info_payload: payload_path,
            payload: metadata.metadata(),
            standard_version: info.standard_version,
            vendor_extension_id: info.vendor_extension_id,
            vendor_extension_version: info.vendor_extension_version,
            vendor_extension_desc: info.vendor_extension_desc,
            functional_mode: info.functional_mode,
            operations_supported: info.operations_supported,
            events_supported: info.events_supported,
            device_properties_supported: info.device_properties_supported,
            capture_formats: info.capture_formats,
            image_formats: info.image_formats,
            manufacturer: info.manufacturer,
            model: info.model,
            device_version: info.device_version,
            serial_number: info.serial_number,
        })
    }
    .await;
    let retention = {
        let state = transport.state.lock().await;
        state
            .inventory_payloads
            .iter()
            .try_for_each(|(transaction, payload)| {
                let name = if *transaction < action_transaction {
                    format!("establishment-device-info-{transaction}.bin")
                } else {
                    "device-info.bin".into()
                };
                std::fs::write(output_dir.join(name), payload)
                    .context("retain received USB DeviceInfo payload")
            })
    };
    let cleanup = transport.cleanup().await;
    let mut result = result;
    for (additional, stage) in [
        (retention, "USB payload retention"),
        (cleanup, "USB cleanup"),
    ] {
        if let Err(additional) = additional {
            result = match result {
                Ok(_) => Err(additional.context(format!("{stage} failed"))),
                Err(primary) => {
                    Err(primary.context(format!("{stage} also failed: {additional:#}")))
                }
            };
        }
    }
    let observation = trace.action(
        store.action_catalog().revision,
        "readDeviceInfo".into(),
        BTreeMap::new(),
        if result.is_ok() {
            ActionOutcome::Succeeded
        } else {
            ActionOutcome::Failed
        },
    );
    match (result, observation) {
        (Ok(report), Ok(())) => {
            std::fs::write(
                output_dir.join("report.json"),
                serde_json::to_vec_pretty(&report)?,
            )?;
            Ok(report)
        }
        (Err(primary), Ok(())) => Err(primary),
        (Err(primary), Err(observation)) => {
            Err(primary.context(format!("USB action observation also failed: {observation}")))
        }
        (Ok(_), Err(observation)) => {
            Err(anyhow::Error::new(observation).context("record USB inventory action observation"))
        }
    }
    .with_context(|| format!("USB inventory on {}", plan.connection))
}

struct UsbTraceObserver(Arc<TraceWriter>);
impl StepObserver for UsbTraceObserver {
    fn on_step(&self, report: StepReport) {
        let _ = self.0.step(&report);
    }
}
impl ConnectionActivityObserver for UsbTraceObserver {
    fn on_activity(&self, event: ConnectionActivityEvent) {
        let _ = self.0.activity(&event);
    }
}

fn encode_command(code: u16, transaction_id: u32, params: Vec<u32>) -> Result<Vec<u8>> {
    protocol_primitives::usb_ptp::encode(&PtpIpPacket::OperationRequest(OperationRequest {
        data_phase_info: 1,
        code,
        transaction_id,
        params,
    }))
    .map_err(|error| anyhow::anyhow!("encode USB command: {error:?}"))
}
fn decode(bytes: &[u8]) -> Result<PtpIpPacket> {
    protocol_primitives::usb_ptp::decode(bytes)
        .map_err(|error| anyhow::anyhow!("decode USB container: {error:?}"))
}
fn usb_error(error: impl std::fmt::Display) -> UsbTransportError {
    UsbTransportError::Failed {
        detail: error.to_string(),
    }
}
fn ptp_error(error: impl std::fmt::Display) -> PtpTransportError {
    PtpTransportError::Failed {
        detail: error.to_string(),
    }
}
