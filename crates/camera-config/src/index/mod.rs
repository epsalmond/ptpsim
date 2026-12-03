//! The manufacturer-index schema and loader (BLE-MVP P0).
//!
//! This module is **additive** alongside the existing per-model + firmware-tier
//! schema in [`crate::model`]. It introduces the schema shape the new iOS app
//! consumes:
//!
//! * a `ManufacturerIndex` lists one or more **models**, each pointing at a body
//!   manifest and declaring `signatures` (BLE-advert detectors, today),
//! * **families** carry shared facts the models `inherits:` from — for BLE that
//!   is the universal GATT catalog, advert constants, and the establishment
//!   plan,
//! * **recognition** is observation→decision (pull model): the app pushes an
//!   advert at `recognize()`; the FFI returns a `Recognition` carrying the
//!   matched signature's `runtime_scope`,
//! * **establishment** is a sequence of step verbs (BLE-only in the MVP)
//!   walked by the app-side dispatcher.
//!
//! Contract: `docs/MANIFEST_SCHEMA.md` (§11 numbering). It is the contract
//! tiebreaker; everywhere this module makes a contract decision the §11
//! reference is named in a doc comment so the source and the plan stay in
//! sync. Where §11 specifies more than this MVP needs (e.g. `bleNotify` with
//! `until: Matches { pattern }`), the type is present and parses; the
//! dispatcher side lands in P1.

mod chunk;
pub mod eval;
pub mod parse;
pub mod types;

pub use parse::ResolvedManufacturerIndex;
pub use types::{
    AcquireFirmwareStep, AcquireSource, AcquireStep, AdvertByteSource, AdvertCapture,
    AdvertPredicate, AwaitSource, BitsAssertion, BleAdvertConstants, BleAdvertSignature,
    BleAwaitDisconnectStep, BleAwaitFailureEvidence, BleAwaitUntilStep, BleConnectStep,
    BleDelayStep, BleDiscoverServicesStep, BleNotificationResponse, BleNotificationWriteEncoding,
    BleNotifyStep, BleNotifyUntil, BlePeripheralNameStep, BleReadStep, BleReconnectPolicy,
    BleRequestMtuStep, BleSubscribeStep, BleWriteChunkStep, BleWriteStep, ByteAssertion, CccdMode,
    ChunkChecksum, ChunkField, ChunkFrameField, Confidence, Encoding, EstablishmentBlock,
    FamilyBleBlock, FamilyBlock, FamilyPcssBlock, FamilyUsbBlock, IfStep, IndexedModel,
    LocalNamePredicate, ManufacturerIndex, MfgDataPredicate, ModelView, NikonLssAuthenticateStep,
    NikonLssReadConnectionConfigurationStep, NotifyCapture, PayloadPredicate, PcssDiscoveryPolicy,
    PcssNotifyPredicate, PcssNotifySignature, Predicate, PredicateOp, ReconnectDisposition,
    ReconnectSuggestion, RetryFailureKind, RetryStep, SessionOpenPolicy, Signature, SignatureKind,
    Step, StepConfirmation, StepOptions, StepValue, SuggestsBlock, Transform,
    UsbAwaitInterruptStep, UsbBulkInStep, UsbBulkOutStep, UsbClaimStep, UsbInterfaceTriple,
    WifiHandoffPolicy, WifiJoinExpiryPolicy, WifiJoinPolicy,
};
