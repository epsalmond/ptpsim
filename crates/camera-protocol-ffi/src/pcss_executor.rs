//! Manifest-driven PCSS discovery and command-session establishment.
//!
//! A recognized subnet-broadcast or explicit-unicast callback is itself a
//! complete rendezvous: its validated endpoint is tried directly. A manifest
//! may authorize one fresh unicast rendezvous to that camera address only when
//! the first endpoint, or the first Init socket I/O on it, is unavailable.

use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::Arc;

use futures_util::future::{select, Either};
use ptp_core::{PtpCodec, PtpIpPacket};

use crate::{ConfigStore, ConnectionActivityObserver, Recognition, TransportError};

#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
/// Raw PCSS socket I/O supplied by the foreign host.
///
/// For command connect and Init I/O, adapters map EOF, connection reset,
/// broken pipe, and write-zero failures to [`TransportError::Disconnected`],
/// connect refusal/unreachability to [`TransportError::ConnectFailed`], and
/// socket deadlines to [`TransportError::Timeout`]. Local framing, validation,
/// trace, and clock failures use [`TransportError::Failed`]. The executor uses
/// that distinction only to select the manifest's one unicast recovery after
/// an unavailable command endpoint or first Init attempt.
pub trait PcssExecutorTransport: Send + Sync {
    async fn bind_callback_listener(&self, port: u16) -> Result<(), TransportError>;
    async fn send_discovery(
        &self,
        destination_ipv4: String,
        destination_port: u16,
        payload: Vec<u8>,
    ) -> Result<(), TransportError>;
    async fn next_callback(&self) -> Result<PcssCallback, TransportError>;
    async fn send_callback_reply(&self, payload: Vec<u8>) -> Result<(), TransportError>;
    async fn close_callback_connection(&self) -> Result<(), TransportError>;
    async fn connect_command(&self, camera_ipv4: String, port: u16) -> Result<(), TransportError>;
    async fn send_command_frame(&self, frame: Vec<u8>) -> Result<(), TransportError>;
    async fn next_command_frame(&self) -> Result<Vec<u8>, TransportError>;
    async fn close_command_connection(&self) -> Result<(), TransportError>;
    async fn sleep(&self, ms: u32) -> Result<(), TransportError>;
}

/// One accepted callback connection and the bytes read from it. The executor
/// needs the TCP peer separately from the payload so it can enforce the PCSS
/// requirement that the peer, the advertised DSC, and (for explicit unicast)
/// the requested camera address agree.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PcssCallback {
    pub peer_ipv4: String,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PcssEstablishmentOutcome {
    pub model: String,
    pub connection: String,
    pub camera_ipv4: String,
    pub camera_name: String,
    pub command_port: u16,
    pub service: String,
    pub connection_number: u32,
    pub responder_guid: Vec<u8>,
    pub responder_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PcssDiscoveryAttemptOutcome {
    SendFailed,
    CallbackTimeout,
    /// The receive operation or its deadline clock failed while waiting.
    CallbackReceiveFailed,
    CallbackRejected,
    CallbackAccepted,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PcssDiscoveryRetryDisposition {
    NotApplicable,
    Scheduled,
    Exhausted,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PcssEstablishmentProgress {
    DiscoveryAttemptStarted {
        ordinal: u32,
        limit: u32,
    },
    DiscoveryAttemptFinished {
        ordinal: u32,
        limit: u32,
        outcome: PcssDiscoveryAttemptOutcome,
        retry_disposition: PcssDiscoveryRetryDisposition,
    },
    CallbackReceived {
        ordinal: u32,
        limit: u32,
    },
    CallbackAccepted {
        command_port: u16,
    },
    CommandOpened {
        command_port: u16,
    },
}

/// Synchronous protocol progress for one known-address establishment.
/// When manifest-authorized endpoint recovery begins a second rendezvous,
/// `acquire_explicit_callback` runs again starting at
/// `DiscoveryAttemptStarted { ordinal: 1, .. }` after the failed connect or
/// `CommandOpened`; that restart marks the recovery round for observers. Keep
/// callbacks short. Cancellation is delivered when Rust drops an unfinished
/// discovery attempt.
#[uniffi::export(with_foreign)]
pub trait PcssEstablishmentObserver: Send + Sync {
    fn record_pcss_establishment_progress(&self, event: PcssEstablishmentProgress);
}

/// The rendezvous that owns an automatic establishment progress event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PcssAutoEstablishmentPhase {
    Broadcast,
    RecoveryUnicast,
}

/// Synchronous progress for automatic establishment. Attempt ordinals
/// restart in the recovery phase. Keep callbacks short.
#[uniffi::export(with_foreign)]
pub trait PcssAutoEstablishmentObserver: Send + Sync {
    fn record_pcss_auto_establishment_progress(
        &self,
        phase: PcssAutoEstablishmentPhase,
        event: PcssEstablishmentProgress,
    );
}

enum AutoCallbackFraming {
    HostManaged,
    FamilyTerminator(Option<Arc<dyn PcssAutoEstablishmentObserver>>),
}

impl AutoCallbackFraming {
    fn progress(&self, phase: PcssAutoEstablishmentPhase) -> Option<AutoProgress<'_>> {
        match self {
            Self::HostManaged => None,
            Self::FamilyTerminator(observer) => observer
                .as_deref()
                .map(|observer| AutoProgress { observer, phase }),
        }
    }

    fn require_recovery_compatibility(
        &self,
        family: &camera_config::index::FamilyPcssBlock,
        knock: &camera_config::PcssKnock,
    ) -> Result<(), PcssExecutorError> {
        if matches!(self, Self::FamilyTerminator(_))
            && (knock.callback_port != family.callback_port || knock.protocol != family.protocol)
        {
            return Err(PcssExecutorError::UnknownPlan {
                detail: "automatic recovery requires the family callback port and protocol".into(),
            });
        }
        Ok(())
    }
}

struct AutoProgress<'a> {
    observer: &'a dyn PcssAutoEstablishmentObserver,
    phase: PcssAutoEstablishmentPhase,
}

impl PcssEstablishmentObserver for AutoProgress<'_> {
    fn record_pcss_establishment_progress(&self, event: PcssEstablishmentProgress) {
        self.observer
            .record_pcss_auto_establishment_progress(self.phase, event);
    }
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PcssExecutorError {
    #[error("unknown PCSS establishment plan: {detail}")]
    UnknownPlan { detail: String },
    #[error("invalid IPv4 address: {detail}")]
    InvalidAddress { detail: String },
    #[error("PCSS discovery exhausted its retry policy")]
    DiscoveryTimedOut,
    #[error("PCSS callback did not identify a supported camera")]
    UnrecognizedCamera,
    #[error("PCSS callback identity does not match model {model}")]
    IdentityMismatch { model: String },
    #[error("camera command endpoint was not ready after {attempts} attempts")]
    EndpointUnavailable { attempts: u32 },
    #[error("PTP/IP Init was rejected with reason 0x{reason:08x}")]
    InitRejected { reason: u32 },
    #[error("unexpected PTP/IP Init response: {detail}")]
    InvalidInitResponse { detail: String },
    #[error("PCSS transport failure: {detail}")]
    Transport { detail: String },
    #[error("PCSS deadline exceeded during {stage}")]
    DeadlineExceeded { stage: String },
}

impl From<TransportError> for PcssExecutorError {
    fn from(error: TransportError) -> Self {
        Self::Transport {
            detail: error.to_string(),
        }
    }
}

/// Return the complete TCP callback delimiter selected for automatic discovery,
/// including the final CRLF. The host can return a callback as soon as this
/// suffix arrives, without waiting for a NUL or socket closure.
#[uniffi::export]
pub fn pcss_auto_callback_terminator(
    store: Arc<ConfigStore>,
) -> Result<Vec<u8>, PcssExecutorError> {
    let policy = select_auto_discovery_policy(manufacturer_index(&store)?)?;
    Ok(protocol_primitives::pcss_notify_message_terminator(
        &policy.protocol,
    ))
}

#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub async fn run_pcss_auto_establishment(
    store: Arc<ConfigStore>,
    broadcast_ipv4: String,
    callback_ipv4: String,
    initiator_guid: Vec<u8>,
    friendly_name: String,
    transport: Arc<dyn PcssExecutorTransport>,
    activity_observer: Option<Arc<dyn ConnectionActivityObserver>>,
) -> Result<PcssEstablishmentOutcome, PcssExecutorError> {
    let _ = activity_observer;
    run_pcss_auto_establishment_with_framing(
        store,
        broadcast_ipv4,
        callback_ipv4,
        initiator_guid,
        friendly_name,
        transport,
        AutoCallbackFraming::HostManaged,
    )
    .await
}

/// Drive automatic establishment over a listener using the family callback
/// terminator. An eligible recovery requires the same callback port and
/// protocol as the listener already uses.
#[uniffi::export]
pub async fn run_pcss_auto_establishment_observed(
    store: Arc<ConfigStore>,
    broadcast_ipv4: String,
    callback_ipv4: String,
    initiator_guid: Vec<u8>,
    friendly_name: String,
    transport: Arc<dyn PcssExecutorTransport>,
    progress_observer: Option<Arc<dyn PcssAutoEstablishmentObserver>>,
) -> Result<PcssEstablishmentOutcome, PcssExecutorError> {
    run_pcss_auto_establishment_with_framing(
        store,
        broadcast_ipv4,
        callback_ipv4,
        initiator_guid,
        friendly_name,
        transport,
        AutoCallbackFraming::FamilyTerminator(progress_observer),
    )
    .await
}

async fn run_pcss_auto_establishment_with_framing(
    store: Arc<ConfigStore>,
    broadcast_ipv4: String,
    callback_ipv4: String,
    initiator_guid: Vec<u8>,
    friendly_name: String,
    transport: Arc<dyn PcssExecutorTransport>,
    framing: AutoCallbackFraming,
) -> Result<PcssEstablishmentOutcome, PcssExecutorError> {
    use PcssDiscoveryAttemptOutcome as Outcome;
    use PcssDiscoveryRetryDisposition as Retry;

    let broadcast = parse_ipv4(&broadcast_ipv4)?;
    let callback = parse_ipv4(&callback_ipv4)?;
    let init = build_init(initiator_guid, callback, &friendly_name)?;
    let index = manufacturer_index(&store)?;
    let policy = select_auto_discovery_policy(index)?;
    let broadcast_progress = framing.progress(PcssAutoEstablishmentPhase::Broadcast);
    let observer = broadcast_progress
        .as_ref()
        .map(|progress| progress as &dyn PcssEstablishmentObserver);

    transport
        .bind_callback_listener(policy.callback_port)
        .await?;
    let discovery = protocol_primitives::pcss_discovery_message(callback, &policy.protocol);
    for ordinal in 1..=policy.discovery.max_attempts {
        let attempt = DiscoveryAttempt::start(observer, ordinal, policy.discovery.max_attempts);
        if let Err(error) = transport
            .send_discovery(broadcast.to_string(), policy.knock_port, discovery.clone())
            .await
        {
            attempt.finish(Outcome::SendFailed, Retry::Terminal);
            return Err(error.into());
        }
        let payload = match with_deadline_source(
            &transport,
            policy.discovery.retry_interval_ms,
            transport.next_callback(),
        )
        .await
        {
            Ok(payload) => payload,
            Err(error) if error.callback_timed_out() => {
                attempt.finish_retryable(Outcome::CallbackTimeout);
                continue;
            }
            Err(error) => {
                attempt.finish(Outcome::CallbackReceiveFailed, Retry::Terminal);
                return Err(error.into_executor("discovery callback"));
            }
        };
        attempt.callback_received();
        let notify =
            match protocol_primitives::parse_pcss_notify(&payload.payload, &policy.protocol) {
                Ok(notify) => notify,
                Err(_) => {
                    attempt.reject_retryable(transport.as_ref()).await;
                    continue;
                }
            };
        let peer = match parse_ipv4(&payload.peer_ipv4) {
            Ok(peer) => peer,
            Err(error) => {
                attempt.finish(Outcome::CallbackRejected, Retry::Terminal);
                let _ = transport.close_callback_connection().await;
                return Err(error);
            }
        };
        if peer != notify.camera_address {
            attempt.reject_retryable(transport.as_ref()).await;
            continue;
        }
        match crate::mfg_index::recognize_pcss(
            index,
            &notify.camera_address.to_string(),
            &notify.camera_name,
            notify.command_port,
            &notify.service,
        ) {
            Recognition::Candidate {
                model, connection, ..
            } => {
                attempt.accept(notify.command_port);
                acknowledge_callback(&transport).await?;
                let plan = connection_plan(&store, &model, &connection)?;
                match establish_endpoint(
                    model.clone(),
                    connection.clone(),
                    notify.clone(),
                    &init,
                    &plan.retries,
                    plan.knock.connect_timeout_ms,
                    &transport,
                    observer,
                    true,
                )
                .await
                {
                    Ok(outcome) => return Ok(outcome),
                    Err(first)
                        if first.recovery_eligible
                            && plan.knock.discovery_targets.recover_endpoint_by_unicast =>
                    {
                        framing.require_recovery_compatibility(&policy, &plan.knock)?;
                        let recovery_progress =
                            framing.progress(PcssAutoEstablishmentPhase::RecoveryUnicast);
                        let recovery_observer = recovery_progress
                            .as_ref()
                            .map(|progress| progress as &dyn PcssEstablishmentObserver);
                        let recovered = acquire_explicit_callback(
                            &store,
                            &model,
                            &connection,
                            notify.camera_address,
                            &plan.knock,
                            callback,
                            &transport,
                            recovery_observer,
                        )
                        .await?;
                        return establish_endpoint(
                            model,
                            connection,
                            recovered,
                            &init,
                            &plan.retries,
                            plan.knock.connect_timeout_ms,
                            &transport,
                            recovery_observer,
                            false,
                        )
                        .await
                        .map_err(|error| error.error);
                    }
                    Err(error) => return Err(error.error),
                }
            }
            Recognition::NoMatch | Recognition::Disambiguate { .. } => {
                attempt.reject_retryable(transport.as_ref()).await;
            }
        }
    }
    Err(PcssExecutorError::DiscoveryTimedOut)
}

#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub async fn run_pcss_known_address_establishment(
    store: Arc<ConfigStore>,
    model: String,
    connection: String,
    camera_ipv4: String,
    callback_ipv4: String,
    initiator_guid: Vec<u8>,
    friendly_name: String,
    transport: Arc<dyn PcssExecutorTransport>,
    activity_observer: Option<Arc<dyn ConnectionActivityObserver>>,
) -> Result<PcssEstablishmentOutcome, PcssExecutorError> {
    let _ = activity_observer;
    run_pcss_known_address_establishment_observed(
        store,
        model,
        connection,
        camera_ipv4,
        callback_ipv4,
        initiator_guid,
        friendly_name,
        transport,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub async fn run_pcss_known_address_establishment_observed(
    store: Arc<ConfigStore>,
    model: String,
    connection: String,
    camera_ipv4: String,
    callback_ipv4: String,
    initiator_guid: Vec<u8>,
    friendly_name: String,
    transport: Arc<dyn PcssExecutorTransport>,
    progress_observer: Option<Arc<dyn PcssEstablishmentObserver>>,
) -> Result<PcssEstablishmentOutcome, PcssExecutorError> {
    let camera = parse_ipv4(&camera_ipv4)?;
    let callback = parse_ipv4(&callback_ipv4)?;
    let init = build_init(initiator_guid, callback, &friendly_name)?;
    let plan = connection_plan(&store, &model, &connection)?;
    transport
        .bind_callback_listener(plan.knock.callback_port)
        .await?;
    let observer = progress_observer.as_deref();
    let notify = acquire_explicit_callback(
        &store,
        &model,
        &connection,
        camera,
        &plan.knock,
        callback,
        &transport,
        observer,
    )
    .await?;
    let permit_recovery = plan.knock.discovery_targets.recover_endpoint_by_unicast;
    match establish_endpoint(
        model.clone(),
        connection.clone(),
        notify,
        &init,
        &plan.retries,
        plan.knock.connect_timeout_ms,
        &transport,
        observer,
        permit_recovery,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(first) if first.recovery_eligible => {
            let recovered = acquire_explicit_callback(
                &store,
                &model,
                &connection,
                camera,
                &plan.knock,
                callback,
                &transport,
                observer,
            )
            .await?;
            establish_endpoint(
                model,
                connection,
                recovered,
                &init,
                &plan.retries,
                plan.knock.connect_timeout_ms,
                &transport,
                observer,
                false,
            )
            .await
            .map_err(|error| error.error)
        }
        Err(error) => Err(error.error),
    }
}

struct DiscoveryAttempt<'a> {
    observer: Option<&'a dyn PcssEstablishmentObserver>,
    ordinal: u32,
    limit: u32,
}

impl<'a> DiscoveryAttempt<'a> {
    fn start(
        observer: Option<&'a dyn PcssEstablishmentObserver>,
        ordinal: u32,
        limit: u32,
    ) -> Self {
        if let Some(observer) = observer {
            observer.record_pcss_establishment_progress(
                PcssEstablishmentProgress::DiscoveryAttemptStarted { ordinal, limit },
            );
        }
        Self {
            observer,
            ordinal,
            limit,
        }
    }

    fn callback_received(&self) {
        if let Some(observer) = self.observer {
            observer.record_pcss_establishment_progress(
                PcssEstablishmentProgress::CallbackReceived {
                    ordinal: self.ordinal,
                    limit: self.limit,
                },
            );
        }
    }

    fn accept(self, command_port: u16) {
        let observer = self.observer;
        self.finish(
            PcssDiscoveryAttemptOutcome::CallbackAccepted,
            PcssDiscoveryRetryDisposition::NotApplicable,
        );
        if let Some(observer) = observer {
            observer.record_pcss_establishment_progress(
                PcssEstablishmentProgress::CallbackAccepted { command_port },
            );
        }
    }

    async fn reject_retryable(self, transport: &dyn PcssExecutorTransport) {
        let _ = transport.close_callback_connection().await;
        self.finish_retryable(PcssDiscoveryAttemptOutcome::CallbackRejected);
    }

    fn finish_retryable(self, outcome: PcssDiscoveryAttemptOutcome) {
        let disposition = if self.ordinal < self.limit {
            PcssDiscoveryRetryDisposition::Scheduled
        } else {
            PcssDiscoveryRetryDisposition::Exhausted
        };
        self.finish(outcome, disposition);
    }

    fn finish(
        mut self,
        outcome: PcssDiscoveryAttemptOutcome,
        disposition: PcssDiscoveryRetryDisposition,
    ) {
        self.report(outcome, disposition);
    }

    fn report(
        &mut self,
        outcome: PcssDiscoveryAttemptOutcome,
        retry_disposition: PcssDiscoveryRetryDisposition,
    ) {
        if let Some(observer) = self.observer.take() {
            observer.record_pcss_establishment_progress(
                PcssEstablishmentProgress::DiscoveryAttemptFinished {
                    ordinal: self.ordinal,
                    limit: self.limit,
                    outcome,
                    retry_disposition,
                },
            );
        }
    }
}

impl Drop for DiscoveryAttempt<'_> {
    fn drop(&mut self) {
        self.report(
            PcssDiscoveryAttemptOutcome::Cancelled,
            PcssDiscoveryRetryDisposition::Terminal,
        );
    }
}

#[derive(Clone)]
struct PcssConnectionPlan {
    knock: camera_config::PcssKnock,
    retries: camera_config::InitRetries,
}

fn connection_plan(
    store: &ConfigStore,
    model: &str,
    connection: &str,
) -> Result<PcssConnectionPlan, PcssExecutorError> {
    let body = store
        .inner
        .body(model)
        .ok_or_else(|| PcssExecutorError::UnknownPlan {
            detail: format!("unknown model '{model}'"),
        })?;
    let connection_config =
        body.connections
            .get(connection)
            .ok_or_else(|| PcssExecutorError::UnknownPlan {
                detail: format!("model '{model}' has no connection '{connection}'"),
            })?;
    let knock = connection_config
        .knock
        .clone()
        .ok_or_else(|| PcssExecutorError::UnknownPlan {
            detail: format!("connection '{connection}' has no PCSS rendezvous"),
        })?;
    Ok(PcssConnectionPlan {
        knock,
        retries: connection_config.init_retries.clone().unwrap_or_default(),
    })
}

fn build_init(
    initiator_guid: Vec<u8>,
    callback: Ipv4Addr,
    friendly_name: &str,
) -> Result<Vec<u8>, PcssExecutorError> {
    let guid: [u8; 16] = initiator_guid.try_into().map_err(|value: Vec<u8>| {
        PcssExecutorError::InvalidInitResponse {
            detail: format!("initiator GUID is {} bytes, expected 16", value.len()),
        }
    })?;
    protocol_primitives::pcss_init_message(guid, callback, friendly_name).map_err(|error| {
        PcssExecutorError::InvalidInitResponse {
            detail: error.to_string(),
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn acquire_explicit_callback(
    store: &ConfigStore,
    model: &str,
    connection: &str,
    camera: Ipv4Addr,
    knock: &camera_config::PcssKnock,
    callback: Ipv4Addr,
    transport: &Arc<dyn PcssExecutorTransport>,
    observer: Option<&dyn PcssEstablishmentObserver>,
) -> Result<protocol_primitives::PcssNotify, PcssExecutorError> {
    use PcssDiscoveryAttemptOutcome as Outcome;
    use PcssDiscoveryRetryDisposition as Retry;

    let discovery = protocol_primitives::pcss_discovery_message(callback, &knock.protocol);
    for ordinal in 1..=knock.max_attempts {
        let attempt = DiscoveryAttempt::start(observer, ordinal, knock.max_attempts);
        if let Err(error) = transport
            .send_discovery(camera.to_string(), knock.knock_port, discovery.clone())
            .await
        {
            attempt.finish(Outcome::SendFailed, Retry::Terminal);
            return Err(error.into());
        }
        let callback_payload = match with_deadline_source(
            transport,
            knock.retry_interval_ms,
            transport.next_callback(),
        )
        .await
        {
            Ok(payload) => payload,
            Err(error) if error.callback_timed_out() => {
                attempt.finish_retryable(Outcome::CallbackTimeout);
                continue;
            }
            Err(error) => {
                attempt.finish(Outcome::CallbackReceiveFailed, Retry::Terminal);
                return Err(error.into_executor("unicast callback"));
            }
        };
        attempt.callback_received();
        let notify = match protocol_primitives::parse_pcss_notify(
            &callback_payload.payload,
            &knock.protocol,
        ) {
            Ok(notify) => notify,
            Err(_) => {
                attempt.reject_retryable(transport.as_ref()).await;
                continue;
            }
        };
        let peer = match parse_ipv4(&callback_payload.peer_ipv4) {
            Ok(peer) => peer,
            Err(error) => {
                attempt.finish(Outcome::CallbackRejected, Retry::Terminal);
                let _ = transport.close_callback_connection().await;
                return Err(error);
            }
        };
        if peer != camera
            || notify.camera_address != camera
            || !matches_model(store, model, connection, &notify)
        {
            attempt.finish(Outcome::CallbackRejected, Retry::Terminal);
            let _ = transport.close_callback_connection().await;
            return Err(PcssExecutorError::IdentityMismatch {
                model: model.into(),
            });
        }
        attempt.accept(notify.command_port);
        acknowledge_callback(transport).await?;
        return Ok(notify);
    }
    Err(PcssExecutorError::DiscoveryTimedOut)
}

struct EndpointAttemptError {
    error: PcssExecutorError,
    recovery_eligible: bool,
}

impl EndpointAttemptError {
    fn terminal(error: PcssExecutorError) -> Self {
        Self {
            error,
            recovery_eligible: false,
        }
    }

    fn endpoint(error: PcssExecutorError) -> Self {
        Self {
            error,
            recovery_eligible: true,
        }
    }
}

enum InitResponse {
    Ack(protocol_primitives::PcssInitAck),
    Fail(u32),
}

fn parse_init_response(frame: &[u8]) -> Result<InitResponse, PcssExecutorError> {
    match protocol_primitives::parse_pcss_init_ack(frame) {
        Ok(ack) => Ok(InitResponse::Ack(ack)),
        Err(ack_error) => match canonical_init_fail_reason(frame) {
            Some(reason) => Ok(InitResponse::Fail(reason)),
            None => match PtpIpPacket::decode(frame) {
                Ok(other) => Err(PcssExecutorError::InvalidInitResponse {
                    detail: format!("expected PCSS InitCommandAck or InitFail, got {other:?}"),
                }),
                Err(_) => Err(PcssExecutorError::InvalidInitResponse {
                    detail: ack_error.to_string(),
                }),
            },
        },
    }
}

fn canonical_init_fail_reason(frame: &[u8]) -> Option<u32> {
    if frame.len() != 12 {
        return None;
    }
    match PtpIpPacket::decode(frame).ok()? {
        PtpIpPacket::InitFail(failure) => Some(failure.reason),
        _ => None,
    }
}

async fn acknowledge_callback(
    transport: &Arc<dyn PcssExecutorTransport>,
) -> Result<(), PcssExecutorError> {
    if let Err(error) = transport
        .send_callback_reply(protocol_primitives::pcss_callback_ack_message())
        .await
    {
        let _ = transport.close_callback_connection().await;
        return Err(error.into());
    }
    transport
        .close_callback_connection()
        .await
        .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
async fn establish_endpoint(
    model: String,
    connection: String,
    notify: protocol_primitives::PcssNotify,
    init: &[u8],
    retries: &camera_config::InitRetries,
    connect_timeout_ms: u32,
    transport: &Arc<dyn PcssExecutorTransport>,
    observer: Option<&dyn PcssEstablishmentObserver>,
    permit_recovery: bool,
) -> Result<PcssEstablishmentOutcome, EndpointAttemptError> {
    let connected = with_deadline_source(
        transport,
        connect_timeout_ms,
        transport.connect_command(notify.camera_address.to_string(), notify.command_port),
    )
    .await;
    if let Err(error) = connected {
        let recovery_eligible = permit_recovery && error.endpoint_eligible();
        let error = error.into_executor("command endpoint connect");
        return Err(finish_failed_endpoint(transport, error, recovery_eligible).await);
    }

    if let Some(observer) = observer {
        observer.record_pcss_establishment_progress(PcssEstablishmentProgress::CommandOpened {
            command_port: notify.command_port,
        });
    }

    for init_attempt in 0..=retries.max {
        if let Err(error) = with_deadline_source(
            transport,
            connect_timeout_ms,
            transport.send_command_frame(init.to_vec()),
        )
        .await
        {
            let recovery_eligible =
                permit_recovery && init_attempt == 0 && error.endpoint_eligible();
            let error = error.into_executor("PTP/IP Init request");
            return Err(finish_failed_endpoint(transport, error, recovery_eligible).await);
        }
        let frame = match with_deadline_source(
            transport,
            connect_timeout_ms,
            transport.next_command_frame(),
        )
        .await
        {
            Ok(frame) => frame,
            Err(error) => {
                let recovery_eligible =
                    permit_recovery && init_attempt == 0 && error.endpoint_eligible();
                let error = error.into_executor("PTP/IP Init response");
                return Err(finish_failed_endpoint(transport, error, recovery_eligible).await);
            }
        };
        match parse_init_response(&frame) {
            Ok(InitResponse::Ack(ack)) => {
                return Ok(PcssEstablishmentOutcome {
                    model,
                    connection,
                    camera_ipv4: notify.camera_address.to_string(),
                    camera_name: notify.camera_name,
                    command_port: notify.command_port,
                    service: notify.service,
                    connection_number: ack.connection_number,
                    responder_guid: ack.responder_guid.to_vec(),
                    responder_name: ack.friendly_name,
                });
            }
            Ok(InitResponse::Fail(reason))
                if init_attempt < retries.max
                    && retries.when_reasons.iter().any(|configured| {
                        camera_config::parse_hex_u32(configured).is_some_and(|code| code == reason)
                    }) =>
            {
                if let Err(error) = transport.sleep(retries.backoff_ms).await {
                    let _ = transport.close_command_connection().await;
                    return Err(EndpointAttemptError::terminal(error.into()));
                }
            }
            Ok(InitResponse::Fail(reason)) => {
                let _ = transport.close_command_connection().await;
                return Err(EndpointAttemptError::terminal(
                    PcssExecutorError::InitRejected { reason },
                ));
            }
            Err(error) => {
                let _ = transport.close_command_connection().await;
                return Err(EndpointAttemptError::terminal(error));
            }
        }
    }
    unreachable!("the inclusive Init retry loop always returns or advances")
}

async fn finish_failed_endpoint(
    transport: &Arc<dyn PcssExecutorTransport>,
    error: PcssExecutorError,
    recovery_eligible: bool,
) -> EndpointAttemptError {
    match transport.close_command_connection().await {
        Err(close_error) if recovery_eligible => EndpointAttemptError::terminal(close_error.into()),
        _ if recovery_eligible => EndpointAttemptError::endpoint(error),
        _ => EndpointAttemptError::terminal(error),
    }
}

fn matches_model(
    store: &ConfigStore,
    model: &str,
    connection: &str,
    notify: &protocol_primitives::PcssNotify,
) -> bool {
    let Some(index) = store.inner.index.as_ref() else {
        return false;
    };
    matches!(
        crate::mfg_index::recognize_pcss(
            index,
            &notify.camera_address.to_string(),
            &notify.camera_name,
            notify.command_port,
            &notify.service,
        ),
        Recognition::Candidate { model: matched_model, connection: matched_connection, .. }
            if matched_model == model && matched_connection == connection
    )
}

fn manufacturer_index(
    store: &ConfigStore,
) -> Result<&camera_config::index::ResolvedManufacturerIndex, PcssExecutorError> {
    store
        .inner
        .index
        .as_ref()
        .ok_or_else(|| PcssExecutorError::UnknownPlan {
            detail: "manufacturer index is not loaded".into(),
        })
}

fn select_auto_discovery_policy(
    index: &camera_config::index::ResolvedManufacturerIndex,
) -> Result<camera_config::index::FamilyPcssBlock, PcssExecutorError> {
    let policy = index
        .models
        .iter()
        .find_map(|model| model.pcss.as_ref())
        .ok_or_else(|| PcssExecutorError::UnknownPlan {
            detail: "manufacturer index has no PCSS discovery policy".into(),
        })?;
    if index
        .models
        .iter()
        .filter_map(|model| model.pcss.as_ref())
        .any(|candidate| candidate != policy)
    {
        return Err(PcssExecutorError::UnknownPlan {
            detail: "manufacturer index has multiple PCSS discovery policies; automatic discovery requires an unambiguous family policy".into(),
        });
    }
    Ok(policy.clone())
}

fn parse_ipv4(value: &str) -> Result<Ipv4Addr, PcssExecutorError> {
    value
        .parse()
        .map_err(|error| PcssExecutorError::InvalidAddress {
            detail: format!("'{value}': {error}"),
        })
}

enum TimedIoError {
    Operation(TransportError),
    Deadline,
    Clock(TransportError),
}

impl TimedIoError {
    fn callback_timed_out(&self) -> bool {
        matches!(
            self,
            Self::Deadline | Self::Operation(TransportError::Timeout { .. })
        )
    }

    fn endpoint_eligible(&self) -> bool {
        match self {
            Self::Operation(error) => transport_error_endpoint_eligible(error),
            Self::Deadline => true,
            Self::Clock(_) => false,
        }
    }

    fn into_executor(self, stage: &str) -> PcssExecutorError {
        match self {
            Self::Operation(error) | Self::Clock(error) => error.into(),
            Self::Deadline => PcssExecutorError::DeadlineExceeded {
                stage: stage.into(),
            },
        }
    }
}

fn transport_error_endpoint_eligible(error: &TransportError) -> bool {
    matches!(
        error,
        TransportError::NotConnected
            | TransportError::Disconnected { .. }
            | TransportError::Timeout { .. }
            | TransportError::ConnectFailed { .. }
    )
}

async fn with_deadline_source<T, F>(
    transport: &Arc<dyn PcssExecutorTransport>,
    timeout_ms: u32,
    future: F,
) -> Result<T, TimedIoError>
where
    F: Future<Output = Result<T, TransportError>>,
{
    match select(Box::pin(future), Box::pin(transport.sleep(timeout_ms))).await {
        Either::Left((result, _)) => result.map_err(TimedIoError::Operation),
        Either::Right((Ok(()), _)) => Err(TimedIoError::Deadline),
        Either::Right((Err(error), _)) => Err(TimedIoError::Clock(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use camera_config::index::{
        FamilyPcssBlock, ModelView, PcssDiscoveryPolicy, ResolvedManufacturerIndex,
    };

    use super::*;

    fn model(id: &str, knock_port: u16) -> ModelView {
        ModelView {
            id: id.into(),
            display_name: id.into(),
            fallback: false,
            manifest_path: PathBuf::from(format!("{id}.yaml")),
            ble: None,
            usb: None,
            pcss: Some(FamilyPcssBlock {
                callback_port: 51560,
                knock_port,
                protocol: "PCSS/1.0".into(),
                discovery: PcssDiscoveryPolicy {
                    retry_interval_ms: 1_000,
                    max_attempts: 10,
                },
            }),
            signatures: Vec::new(),
        }
    }

    #[test]
    fn auto_discovery_rejects_ambiguous_family_policies() {
        let index = ResolvedManufacturerIndex {
            manufacturer: "example".into(),
            models: vec![model("one", 51562), model("two", 51563)],
        };

        assert!(matches!(
            select_auto_discovery_policy(&index),
            Err(PcssExecutorError::UnknownPlan { .. })
        ));
    }
}
