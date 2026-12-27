// bindings/napi/src/dispatch.rs
//! F01 N-API dispatch: packed Node/desktop consumers execute BLE work in
//! the candidate Rust runtime.
//!
//! [`UbmCentral`] owns one [`DesktopCentral`] over a [`DispatchRadio`]
//! boundary: the production btleplug radio ([`UbmCentral::open`]) or the
//! deterministic synthetic radio ([`UbmCentral::open_synthetic`], the
//! hardware-free CI leg). Every op — scan, connect, discover, read, write,
//! subscribe, notifications, cancel, shutdown — runs inside `ubm-desktop` /
//! `ubm-core`; TypeScript schedules nothing. Failures cross as JS `Error`s
//! whose message carries the frozen `code|domain|operation|detail` wire
//! form, so consumers assert the exact Rust-issued identity.
//!
//! Byte ownership mirrors the echo surface: `Buffer`s are copied into owned
//! `Vec<u8>` on entry and fresh `Buffer`s are built from owned `Vec<u8>` on
//! exit. Rust never retains a borrow of JS memory.
//!
//! The synthetic staging methods (`stage_*`, `block_radio_op`) are the
//! documented input surface of the synthetic radio (a simulator's virtual
//! beacons), not test probes: on the production radio they reject loudly
//! with `capability.unsupported`, never silently.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};

use std::sync::Arc;

use sha2::{Digest, Sha256};

use ubm_desktop::central::ControllerFuture;

use napi::bindgen_prelude::{Buffer, Either, Either3, Null, Promise, Result};
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction, JsObject};
use napi::{Error, Status};
use napi_derive::napi;
use tokio::sync::broadcast::{self, error::TryRecvError};
use tokio::sync::Mutex as AsyncMutex;
use ubm_core::central::ScanDuplicatePolicy;
use ubm_core::contracts::{BleErrorCode, BleErrorDomain, CommitState, CoreError, OperationId};
#[cfg(test)]
use ubm_core::ownership::CleanupState;
use ubm_core::streams::OverflowPolicy;
use ubm_desktop::boundary::{AdapterLossCause, AdmissionPolicy};
use ubm_desktop::central::{AdapterResetEvent, CentralSignal};
use ubm_desktop::executor::desktop_runtime;
use ubm_desktop::{
    desktop_capability_states, AdapterAuthorization, AdapterEvent, AdapterPowerState, AddressType,
    AdvertisementExtras, BluezBus, BtleplugRadio, Budget, CancelAck, CancelPairingOutcome,
    CentralProfile, CharacteristicAccess, CompletionOutcome, ConnectionParametersEvent,
    DeliveryMode, DesktopCentral, DesktopError, DesktopOs, DiscoveredPath, FakeRadio, FaultOp,
    InstanceKey, InvalidationCause, LifecycleEvent, LifecycleKind, ManufacturerData,
    NotificationPoll, ObservationSource, ObservedDelivery, OpControl, OpTicket, PairOutcome,
    PairRequest, PairingGeneration, PairingGenerationController, PathSelector, PeerSnapshot,
    PlatformDetail, PlatformValue, PropertyFlags, RadioBoundary, RadioCloseFailure, RadioEvent,
    Retryability, ScanFilterSpec, ScanStop, ScanTerminalEvent, SecureConnections, SecurityEvent,
    SecurityState, ServiceAccess, ServiceData, ServiceSnapshot, SourceUncertaintyEvent,
    UnpairOutcome, WriteLimits, WriteReadinessEvent,
};

/// Typed dispatch failure carrying a frozen C-UBM identity. [`DesktopError`]
/// and [`CoreError`] identities pass through verbatim, with the outcome facts
/// the central observed (retryability, commit state); only malformed JS
/// input and synthetic-only staging on the production radio originate here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchError {
    code: &'static str,
    domain: &'static str,
    operation: String,
    retryability: &'static str,
    commit: &'static str,
    /// The platform's own answer (finding 113) as the wire's JSON field;
    /// absent when the error carries none (boxed: the error stays small).
    platform: Option<Box<str>>,
    detail: Box<str>,
}

impl DispatchError {
    fn new(
        code: &'static str,
        domain: &'static str,
        operation: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code,
            domain,
            operation: operation.into(),
            retryability: Retryability::Never.as_str(),
            commit: "",
            platform: None,
            detail: detail.into().into_boxed_str(),
        }
    }

    /// Frozen wire form
    /// `code|domain|operation|retryability|commit|platform|detail`
    /// (`ubm-napi-error/3`). `commit` is empty when the central does not know
    /// it; `retryability` is the central's answer, never derived from the
    /// code, so a dispatched write that may have committed stays `never`.
    /// `platform` is the platform detail as JSON (`{domain, code, message,
    /// metadata}`, no `|`), or empty.
    fn wire_message(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.code,
            self.domain,
            self.operation,
            self.retryability,
            self.commit,
            self.platform.as_deref().unwrap_or(""),
            self.detail
        )
    }
}

/// The largest integer a JS number holds exactly.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// A JSON string literal; `|` is escaped so the field never splits the wire.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\u007c"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if u32::from(control) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", u32::from(control)));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The wire's platform field: the platform detail as one JSON object. An
/// integer a JS number cannot hold exactly crosses as its decimal string.
fn platform_wire(platform: &PlatformDetail) -> String {
    let metadata = platform
        .metadata
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "__proto__" | "constructor" | "prototype"))
        .map(|(key, value)| {
            let value = match value {
                PlatformValue::Int(number)
                    if number.unsigned_abs() <= MAX_SAFE_INTEGER.unsigned_abs() =>
                {
                    number.to_string()
                }
                PlatformValue::Int(number) => json_string(&number.to_string()),
                PlatformValue::Text(text) => json_string(text),
                PlatformValue::Bool(flag) => flag.to_string(),
            };
            format!("{}:{}", json_string(key), value)
        })
        .collect::<Vec<_>>()
        .join(",");
    let entries = platform
        .metadata_entries
        .as_ref()
        .map_or_else(String::new, |entries| {
            let entries = entries
                .iter()
                .map(|entry| {
                    let (kind, value) = match &entry.value {
                        PlatformValue::Int(number) => ("int", json_string(&number.to_string())),
                        PlatformValue::Text(text) => ("text", json_string(text)),
                        PlatformValue::Bool(flag) => ("bool", flag.to_string()),
                    };
                    format!(
                        "{{\"key\":{},\"value\":{{\"kind\":\"{}\",\"value\":{}}}}}",
                        json_string(&entry.key),
                        kind,
                        value
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!(",\"metadataEntries\":[{entries}]")
        });
    format!(
        "{{\"domain\":{},\"code\":{},\"message\":{},\"metadata\":{{{}}}{}}}",
        json_string(&platform.domain),
        json_string(&platform.code),
        platform
            .message
            .as_deref()
            .map_or_else(|| "null".to_owned(), json_string),
        metadata,
        entries
    )
}

impl From<DesktopError> for DispatchError {
    fn from(error: DesktopError) -> Self {
        Self {
            code: error.code_str(),
            domain: error.domain().as_str(),
            operation: error.operation().to_owned(),
            retryability: error.retryability().as_str(),
            commit: error.commit().map_or("", CommitState::as_str),
            platform: error
                .platform()
                .map(|platform| platform_wire(platform).into_boxed_str()),
            detail: error.detail().unwrap_or("").into(),
        }
    }
}

impl From<CoreError> for DispatchError {
    fn from(error: CoreError) -> Self {
        Self {
            code: error.code().as_str(),
            domain: error.domain().as_str(),
            operation: error.operation().to_owned(),
            retryability: Retryability::Never.as_str(),
            commit: "",
            platform: None,
            detail: "".into(),
        }
    }
}

fn to_napi(error: DispatchError) -> Error {
    Error::new(Status::GenericFailure, error.wire_message())
}

fn overflow_error(operation: &'static str) -> DispatchError {
    DispatchError::new(
        "lifecycle.invariant-violation",
        "core",
        operation,
        "count-overflow",
    )
}

/// The radio behind a dispatch central: production btleplug or the
/// deterministic synthetic boundary. One enum (not a trait object) so the
/// central stays a concrete `Send + Sync + 'static` type.
enum DispatchRadio {
    // Boxed: both radios carry hundreds of bytes of queues/handles and the
    // central holds exactly one boundary, so indirection is free and the
    // enum stays pointer-sized (clippy::large-enum-variant).
    Radio(Box<BtleplugRadio>),
    Synthetic(Box<FakeRadio>),
}

impl DispatchRadio {
    /// The synthetic radio, or a loud rejection on the production radio:
    /// staging methods never touch real hardware, silently or otherwise.
    fn synthetic(&self, operation: &'static str) -> std::result::Result<&FakeRadio, DispatchError> {
        match self {
            Self::Synthetic(radio) => Ok(radio.as_ref()),
            Self::Radio(_) => Err(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Capability.as_str(),
                operation,
                "synthetic-only staging on the production radio",
            )),
        }
    }
}

// `async fn` satisfies the trait's `-> impl Future` seams; each arm's
// future is `Send`, so the combined future is too.

impl RadioBoundary for DispatchRadio {
    fn native_consumer_supported(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.native_consumer_supported(),
            Self::Synthetic(radio) => radio.native_consumer_supported(),
        }
    }
    fn ordered_marker_write_supported(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.ordered_marker_write_supported(),
            Self::Synthetic(radio) => radio.ordered_marker_write_supported(),
        }
    }
    fn ordered_recording_reclaim_supported(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.ordered_recording_reclaim_supported(),
            Self::Synthetic(radio) => radio.ordered_recording_reclaim_supported(),
        }
    }
    async fn open_ordered_reclaim_authority(
        &self,
        request: u64,
    ) -> std::result::Result<u64, DesktopError> {
        match self {
            Self::Radio(r) => r.open_ordered_reclaim_authority(request).await,
            Self::Synthetic(r) => r.open_ordered_reclaim_authority(request).await,
        }
    }
    async fn forget_ordered_reclaim_open(
        &self,
        request: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.forget_ordered_reclaim_open(request).await,
            Self::Synthetic(r) => r.forget_ordered_reclaim_open(request).await,
        }
    }
    async fn close_ordered_reclaim_authority(
        &self,
        id: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.close_ordered_reclaim_authority(id).await,
            Self::Synthetic(r) => r.close_ordered_reclaim_authority(id).await,
        }
    }
    async fn forget_ordered_reclaim_authority(
        &self,
        id: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.forget_ordered_reclaim_authority(id).await,
            Self::Synthetic(r) => r.forget_ordered_reclaim_authority(id).await,
        }
    }
    async fn reserve_ordered_reclaim_permit(
        &self,
        request: &ubm_desktop::boundary::OrderedReclaimPermitRequest,
    ) -> std::result::Result<u64, DesktopError> {
        match self {
            Self::Radio(r) => r.reserve_ordered_reclaim_permit(request).await,
            Self::Synthetic(r) => r.reserve_ordered_reclaim_permit(request).await,
        }
    }
    async fn forget_ordered_reclaim_permit_request(
        &self,
        request: &ubm_desktop::boundary::OrderedReclaimPermitRequest,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.forget_ordered_reclaim_permit_request(request).await,
            Self::Synthetic(r) => r.forget_ordered_reclaim_permit_request(request).await,
        }
    }
    fn ordered_reclaim_requires_snapshot_binding(&self) -> bool {
        match self {
            Self::Radio(r) => r.ordered_reclaim_requires_snapshot_binding(),
            Self::Synthetic(r) => r.ordered_reclaim_requires_snapshot_binding(),
        }
    }
    fn bind_ordered_reclaim_snapshot(
        &self,
        peer: &str,
        generation: &str,
        identity: &ubm_desktop::boundary::GattSnapshotIdentity,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.bind_ordered_reclaim_snapshot(peer, generation, identity),
            Self::Synthetic(r) => r.bind_ordered_reclaim_snapshot(peer, generation, identity),
        }
    }
    async fn acquire_ordered_reclaim_graph(
        &self,
        key: &ubm_desktop::boundary::OrderedReclaimGraphKey,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedReclaimGraphAcquire, DesktopError> {
        match self {
            Self::Radio(r) => r.acquire_ordered_reclaim_graph(key).await,
            Self::Synthetic(r) => r.acquire_ordered_reclaim_graph(key).await,
        }
    }
    async fn commit_ordered_reclaim_graph(
        &self,
        key: &ubm_desktop::boundary::OrderedReclaimGraphKey,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedReclaimGraphCommit, DesktopError> {
        match self {
            Self::Radio(r) => r.commit_ordered_reclaim_graph(key).await,
            Self::Synthetic(r) => r.commit_ordered_reclaim_graph(key).await,
        }
    }
    async fn release_ordered_reclaim_graph(
        &self,
        key: &ubm_desktop::boundary::OrderedReclaimGraphKey,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.release_ordered_reclaim_graph(key).await,
            Self::Synthetic(r) => r.release_ordered_reclaim_graph(key).await,
        }
    }
    async fn forget_ordered_reclaim_graph(
        &self,
        key: &ubm_desktop::boundary::OrderedReclaimGraphKey,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(r) => r.forget_ordered_reclaim_graph(key).await,
            Self::Synthetic(r) => r.forget_ordered_reclaim_graph(key).await,
        }
    }
    async fn start_ordered_marker_write(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        request: &ubm_desktop::boundary::OrderedMarkerWriteRequest,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedMarkerWriteStatus, DesktopError> {
        match self {
            Self::Radio(radio) => radio.start_ordered_marker_write(lease, request).await,
            Self::Synthetic(radio) => radio.start_ordered_marker_write(lease, request).await,
        }
    }
    async fn ordered_marker_write_status(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        request: &ubm_desktop::boundary::OrderedMarkerWriteRequest,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedMarkerWriteStatus, DesktopError> {
        match self {
            Self::Radio(radio) => radio.ordered_marker_write_status(lease, request).await,
            Self::Synthetic(radio) => radio.ordered_marker_write_status(lease, request).await,
        }
    }
    async fn cancel_ordered_marker_write(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        request: &ubm_desktop::boundary::OrderedMarkerWriteRequest,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedMarkerWriteStatus, DesktopError> {
        match self {
            Self::Radio(radio) => radio.cancel_ordered_marker_write(lease, request).await,
            Self::Synthetic(radio) => radio.cancel_ordered_marker_write(lease, request).await,
        }
    }
    async fn forget_ordered_marker_write(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        request: &ubm_desktop::boundary::OrderedMarkerWriteRequest,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.forget_ordered_marker_write(lease, request).await,
            Self::Synthetic(radio) => radio.forget_ordered_marker_write(lease, request).await,
        }
    }
    fn reserve_ordered_marker(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        id: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.reserve_ordered_marker(lease, id),
            Self::Synthetic(radio) => radio.reserve_ordered_marker(lease, id),
        }
    }
    fn ordered_marker_credit_pending(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        id: u64,
    ) -> std::result::Result<bool, DesktopError> {
        match self {
            Self::Radio(radio) => radio.ordered_marker_credit_pending(lease, id),
            Self::Synthetic(radio) => radio.ordered_marker_credit_pending(lease, id),
        }
    }
    fn release_ordered_marker(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        id: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.release_ordered_marker(lease, id),
            Self::Synthetic(radio) => radio.release_ordered_marker(lease, id),
        }
    }
    fn attach_ordered_wake(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        wake: std::sync::Arc<tokio::sync::Notify>,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.attach_ordered_wake(lease, wake),
            Self::Synthetic(radio) => radio.attach_ordered_wake(lease, wake),
        }
    }
    async fn flush_peer_notification_source(
        &self,
        peer: &str,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.flush_peer_notification_source(peer).await,
            Self::Synthetic(radio) => radio.flush_peer_notification_source(peer).await,
        }
    }
    fn ordered_source_requires_snapshot_identity(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.ordered_source_requires_snapshot_identity(),
            Self::Synthetic(radio) => radio.ordered_source_requires_snapshot_identity(),
        }
    }
    async fn prepare_ordered_source(
        &self,
        request: ubm_desktop::boundary::OrderedSourceRequest,
    ) -> std::result::Result<
        ubm_desktop::boundary::OrderedSourceLease,
        ubm_desktop::boundary::OrderedSourceFailure,
    > {
        match self {
            Self::Radio(radio) => radio.prepare_ordered_source(request).await,
            Self::Synthetic(radio) => radio.prepare_ordered_source(request).await,
        }
    }
    async fn recover_ordered_source(
        &self,
        peer: &str,
        id: u64,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedSourceRecovery, DesktopError> {
        match self {
            Self::Radio(radio) => radio.recover_ordered_source(peer, id).await,
            Self::Synthetic(radio) => radio.recover_ordered_source(peer, id).await,
        }
    }
    async fn ordered_source_installed(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.ordered_source_installed(lease).await,
            Self::Synthetic(radio) => radio.ordered_source_installed(lease).await,
        }
    }
    async fn retain_ordered_source_claim(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        id: u64,
        membership: ubm_core::ordered_notifications::Membership,
        activation: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .retain_ordered_source_claim(lease, id, membership, activation)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .retain_ordered_source_claim(lease, id, membership, activation)
                    .await
            }
        }
    }
    async fn confirm_ordered_source_cleanup(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        id: u64,
        membership: ubm_core::ordered_notifications::Membership,
        activation: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .confirm_ordered_source_cleanup(lease, id, membership, activation)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .confirm_ordered_source_cleanup(lease, id, membership, activation)
                    .await
            }
        }
    }
    async fn retire_ordered_member(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member_id: u64,
        membership: ubm_core::ordered_notifications::Membership,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .retire_ordered_member(lease, member_id, membership)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .retire_ordered_member(lease, member_id, membership)
                    .await
            }
        }
    }
    async fn reregister_ordered_member(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        old: ubm_core::ordered_notifications::Membership,
    ) -> std::result::Result<ubm_core::ordered_notifications::Membership, DesktopError> {
        match self {
            Self::Radio(radio) => radio.reregister_ordered_member(lease, member, old).await,
            Self::Synthetic(radio) => radio.reregister_ordered_member(lease, member, old).await,
        }
    }
    async fn abandon_ordered_renewal(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        old: ubm_core::ordered_notifications::Membership,
        new: Option<ubm_core::ordered_notifications::Membership>,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedRenewalAbandon, DesktopError> {
        match self {
            Self::Radio(radio) => radio.abandon_ordered_renewal(lease, member, old, new).await,
            Self::Synthetic(radio) => radio.abandon_ordered_renewal(lease, member, old, new).await,
        }
    }
    fn rebind_ordered_member(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        old: ubm_core::ordered_notifications::Membership,
        new: ubm_core::ordered_notifications::Membership,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.rebind_ordered_member(lease, member, old, new),
            Self::Synthetic(radio) => radio.rebind_ordered_member(lease, member, old, new),
        }
    }
    async fn resume_ordered_member(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        membership: ubm_core::ordered_notifications::Membership,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.resume_ordered_member(lease, member, membership).await,
            Self::Synthetic(radio) => radio.resume_ordered_member(lease, member, membership).await,
        }
    }
    async fn poll_ordered_source(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
    ) -> std::result::Result<ubm_core::ordered_notifications::Poll, DesktopError> {
        match self {
            Self::Radio(radio) => radio.poll_ordered_source(lease).await,
            Self::Synthetic(radio) => radio.poll_ordered_source(lease).await,
        }
    }
    fn update_ordered_source(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        transition: ubm_desktop::boundary::OrderedSourceTransition,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.update_ordered_source(lease, transition),
            Self::Synthetic(radio) => radio.update_ordered_source(lease, transition),
        }
    }
    fn ordered_source_status(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedSourceStatus, DesktopError> {
        match self {
            Self::Radio(radio) => radio.ordered_source_status(lease),
            Self::Synthetic(radio) => radio.ordered_source_status(lease),
        }
    }
    fn increase_ordered_byte_capacity(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        max_bytes: usize,
    ) -> std::result::Result<usize, DesktopError> {
        match self {
            Self::Radio(radio) => radio.increase_ordered_byte_capacity(lease, max_bytes),
            Self::Synthetic(radio) => radio.increase_ordered_byte_capacity(lease, max_bytes),
        }
    }
    async fn fence_ordered_source(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.fence_ordered_source(lease).await,
            Self::Synthetic(radio) => radio.fence_ordered_source(lease).await,
        }
    }
    async fn retire_ordered_source(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        reason: ubm_core::ordered_notifications::EndReason,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.retire_ordered_source(lease, reason).await,
            Self::Synthetic(radio) => radio.retire_ordered_source(lease, reason).await,
        }
    }
    async fn seal_ordered_source(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedSourceSeal, DesktopError> {
        match self {
            Self::Radio(radio) => radio.seal_ordered_source(lease).await,
            Self::Synthetic(radio) => radio.seal_ordered_source(lease).await,
        }
    }
    async fn release_ordered_source(
        &self,
        cleanup: &ubm_desktop::boundary::OrderedSourceCleanup,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedSourceRelease, DesktopError> {
        match self {
            Self::Radio(radio) => radio.release_ordered_source(cleanup).await,
            Self::Synthetic(radio) => radio.release_ordered_source(cleanup).await,
        }
    }
    async fn prepare_notification_activation(
        &self,
        scope: &ubm_desktop::boundary::InstanceKey,
        epoch: u64,
        requested: Option<DeliveryMode>,
        preferred: Option<DeliveryMode>,
    ) -> std::result::Result<ubm_desktop::boundary::PreparedNotificationActivation, DesktopError>
    {
        match self {
            Self::Radio(radio) => {
                radio
                    .prepare_notification_activation(scope, epoch, requested, preferred)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .prepare_notification_activation(scope, epoch, requested, preferred)
                    .await
            }
        }
    }
    fn retains_prepared_notification(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.retains_prepared_notification(),
            Self::Synthetic(radio) => radio.retains_prepared_notification(),
        }
    }
    async fn dispatch_prepared_notification(
        &self,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<ObservedDelivery, DesktopError> {
        match self {
            Self::Radio(radio) => radio.dispatch_prepared_notification(prepared).await,
            Self::Synthetic(radio) => radio.dispatch_prepared_notification(prepared).await,
        }
    }
    fn reserve_ordered_notification(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        membership: ubm_core::ordered_notifications::Membership,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio.reserve_ordered_notification(lease, member, membership, prepared)
            }
            Self::Synthetic(radio) => {
                radio.reserve_ordered_notification(lease, member, membership, prepared)
            }
        }
    }
    async fn dispatch_ordered_notification(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        membership: ubm_core::ordered_notifications::Membership,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<ObservedDelivery, DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .dispatch_ordered_notification(lease, member, membership, prepared)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .dispatch_ordered_notification(lease, member, membership, prepared)
                    .await
            }
        }
    }
    async fn ordered_notification_settlement(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        membership: ubm_core::ordered_notifications::Membership,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<ubm_desktop::boundary::OrderedNotificationSettlement, DesktopError>
    {
        match self {
            Self::Radio(radio) => {
                radio
                    .ordered_notification_settlement(lease, member, membership, prepared)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .ordered_notification_settlement(lease, member, membership, prepared)
                    .await
            }
        }
    }
    async fn release_ordered_notification(
        &self,
        lease: &ubm_desktop::boundary::OrderedSourceLease,
        member: u64,
        membership: ubm_core::ordered_notifications::Membership,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .release_ordered_notification(lease, member, membership, prepared)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .release_ordered_notification(lease, member, membership, prepared)
                    .await
            }
        }
    }
    async fn release_prepared_notification(
        &self,
        prepared: &ubm_desktop::boundary::PreparedNotificationActivation,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.release_prepared_notification(prepared).await,
            Self::Synthetic(radio) => radio.release_prepared_notification(prepared).await,
        }
    }
    async fn acquire_gatt(
        &self,
        scope: &ubm_desktop::boundary::InstanceKey,
        kind: ubm_desktop::acquired_gatt::AcquisitionKind,
    ) -> std::result::Result<ubm_desktop::acquired_gatt::AcquiredGattTransport, DesktopError> {
        match self {
            Self::Radio(radio) => radio.acquire_gatt(scope, kind).await,
            Self::Synthetic(radio) => radio.acquire_gatt(scope, kind).await,
        }
    }

    #[cfg(target_os = "linux")]
    fn reserve_physical_loss(
        &self,
        peer: &str,
        generation: u64,
        reason: u8,
    ) -> ubm_desktop::boundary::PhysicalLossReservation {
        match self {
            Self::Radio(radio) => radio.reserve_physical_loss(peer, generation, reason),
            Self::Synthetic(radio) => radio.reserve_physical_loss(peer, generation, reason),
        }
    }

    #[cfg(target_os = "linux")]
    async fn fence_reserved_physical_loss(
        &self,
        permit: &ubm_desktop::boundary::PhysicalLossPermit,
    ) -> ubm_desktop::boundary::PhysicalLossFence {
        match self {
            Self::Radio(radio) => radio.fence_reserved_physical_loss(permit).await,
            Self::Synthetic(radio) => radio.fence_reserved_physical_loss(permit).await,
        }
    }

    #[cfg(target_os = "linux")]
    async fn fence_physical_loss(
        &self,
        peer: &str,
        generation: u64,
        reason: u8,
    ) -> ubm_desktop::boundary::PhysicalLossFence {
        match self {
            Self::Radio(radio) => radio.fence_physical_loss(peer, generation, reason).await,
            Self::Synthetic(radio) => radio.fence_physical_loss(peer, generation, reason).await,
        }
    }

    #[cfg(target_os = "linux")]
    async fn accept_physical_loss(&self, peer: &str, generation: u64, reason: u8) -> bool {
        match self {
            Self::Radio(radio) => radio.accept_physical_loss(peer, generation, reason).await,
            Self::Synthetic(radio) => radio.accept_physical_loss(peer, generation, reason).await,
        }
    }

    fn gatt_snapshot_identity(
        &self,
        peer_id: &str,
    ) -> std::result::Result<Option<ubm_desktop::boundary::GattSnapshotIdentity>, DesktopError>
    {
        match self {
            Self::Radio(radio) => radio.gatt_snapshot_identity(peer_id),
            Self::Synthetic(radio) => radio.gatt_snapshot_identity(peer_id),
        }
    }

    async fn discover_scoped(
        &self,
        peer_id: &str,
    ) -> std::result::Result<
        (
            Vec<ServiceSnapshot>,
            Option<ubm_desktop::boundary::GattSnapshotIdentity>,
        ),
        DesktopError,
    > {
        match self {
            Self::Radio(radio) => radio.discover_scoped(peer_id).await,
            Self::Synthetic(radio) => radio.discover_scoped(peer_id).await,
        }
    }

    async fn peer_directory_capability_limitations(
        &self,
    ) -> std::result::Result<(Option<&'static str>, Option<&'static str>), DesktopError> {
        match self {
            Self::Radio(radio) => radio.peer_directory_capability_limitations().await,
            Self::Synthetic(radio) => radio.peer_directory_capability_limitations().await,
        }
    }

    async fn known_directory_peers(
        &self,
    ) -> std::result::Result<Vec<ubm_desktop::DirectoryPeer>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.known_directory_peers().await,
            Self::Synthetic(radio) => radio.known_directory_peers().await,
        }
    }

    async fn connected_peers(
        &self,
        services: &[String],
    ) -> std::result::Result<Vec<ubm_desktop::DirectoryPeer>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.connected_peers(services).await,
            Self::Synthetic(radio) => radio.connected_peers(services).await,
        }
    }

    async fn bonded_peers(
        &self,
    ) -> std::result::Result<Vec<ubm_desktop::DirectoryPeer>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.bonded_peers().await,
            Self::Synthetic(radio) => radio.bonded_peers().await,
        }
    }
    async fn connect_when_available(
        &self,
        peer_id: &str,
        expected_generation: &str,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .connect_when_available(peer_id, expected_generation)
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .connect_when_available(peer_id, expected_generation)
                    .await
            }
        }
    }
    async fn resolve_peer(
        &self,
        peer_id: &str,
    ) -> std::result::Result<Option<ubm_desktop::DirectoryPeer>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.resolve_peer(peer_id).await,
            Self::Synthetic(radio) => radio.resolve_peer(peer_id).await,
        }
    }
    fn canonical_peer_id(&self, peer_id: &str) -> String {
        match self {
            Self::Radio(radio) => radio.canonical_peer_id(peer_id),
            Self::Synthetic(radio) => radio.canonical_peer_id(peer_id),
        }
    }

    fn validate_peer_identity(
        &self,
        peer_id: &str,
        operation: &str,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.validate_peer_identity(peer_id, operation),
            Self::Synthetic(radio) => radio.validate_peer_identity(peer_id, operation),
        }
    }

    // Each radio's own per-OS admission and loss policy (findings 57/58):
    // the trait defaults (no gate, no teardown) would silently disable both
    // on the production radio.
    fn admission_policy(&self) -> AdmissionPolicy {
        match self {
            Self::Radio(radio) => radio.admission_policy(),
            Self::Synthetic(radio) => radio.admission_policy(),
        }
    }

    fn connection_capability_limitation(&self) -> Option<&'static str> {
        match self {
            Self::Radio(radio) => radio.connection_capability_limitation(),
            Self::Synthetic(radio) => radio.connection_capability_limitation(),
        }
    }

    fn when_available_capability_limitation(
        &self,
    ) -> Option<(ubm_core::central::CapabilityState, &'static str)> {
        match self {
            Self::Radio(radio) => radio.when_available_capability_limitation(),
            Self::Synthetic(radio) => radio.when_available_capability_limitation(),
        }
    }

    fn tears_down_on_adapter_loss(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.tears_down_on_adapter_loss(),
            Self::Synthetic(radio) => radio.tears_down_on_adapter_loss(),
        }
    }

    fn connection_phy_capability_limitation(
        &self,
    ) -> std::result::Result<Option<&'static str>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.connection_phy_capability_limitation(),
            Self::Synthetic(radio) => radio.connection_phy_capability_limitation(),
        }
    }

    fn connection_parameters_capability_limitation(
        &self,
    ) -> std::result::Result<Option<&'static str>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.connection_parameters_capability_limitation(),
            Self::Synthetic(radio) => radio.connection_parameters_capability_limitation(),
        }
    }

    // Notifications the radio's intake dropped (finding 131): the trait
    // default of 0 would hide every ingress drop on both radios.
    fn ingress_notification_drops(&self) -> u64 {
        match self {
            Self::Radio(radio) => radio.ingress_notification_drops(),
            Self::Synthetic(radio) => radio.ingress_notification_drops(),
        }
    }

    fn read_peer_notification_failure_recovery(
        &self,
        descriptor: &ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
        offset: u64,
    ) -> impl std::future::Future<
        Output = std::result::Result<
            ubm_core::oversized_evidence::PeerSourceFailureChunk,
            DesktopError,
        >,
    > + Send
           + '_ {
        let descriptor = *descriptor;
        async move {
            match self {
                Self::Radio(radio) => {
                    radio
                        .read_peer_notification_failure_recovery(&descriptor, offset)
                        .await
                }
                Self::Synthetic(radio) => {
                    radio
                        .read_peer_notification_failure_recovery(&descriptor, offset)
                        .await
                }
            }
        }
    }

    fn ack_peer_notification_failure_recovery(
        &self,
        descriptor: &ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
    ) -> impl std::future::Future<Output = std::result::Result<(), DesktopError>> + Send + '_ {
        let descriptor = *descriptor;
        async move {
            match self {
                Self::Radio(radio) => {
                    radio
                        .ack_peer_notification_failure_recovery(&descriptor)
                        .await
                }
                Self::Synthetic(radio) => {
                    radio
                        .ack_peer_notification_failure_recovery(&descriptor)
                        .await
                }
            }
        }
    }

    fn prepare_peer_notification_failure_recovery_ack(
        &self,
        descriptor: &ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
    ) -> impl std::future::Future<Output = std::result::Result<String, DesktopError>> + Send + '_
    {
        let descriptor = *descriptor;
        async move {
            match self {
                Self::Radio(radio) => {
                    radio
                        .prepare_peer_notification_failure_recovery_ack(&descriptor)
                        .await
                }
                Self::Synthetic(radio) => {
                    radio
                        .prepare_peer_notification_failure_recovery_ack(&descriptor)
                        .await
                }
            }
        }
    }

    fn begin_peer_notification_failure_recovery_ack(
        &self,
        descriptor: &ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
        source_ack_id: &str,
    ) -> impl std::future::Future<Output = std::result::Result<String, DesktopError>> + Send + '_
    {
        let descriptor = *descriptor;
        let source_ack_id = source_ack_id.to_owned();
        async move {
            match self {
                Self::Radio(radio) => {
                    radio
                        .begin_peer_notification_failure_recovery_ack(&descriptor, &source_ack_id)
                        .await
                }
                Self::Synthetic(radio) => {
                    radio
                        .begin_peer_notification_failure_recovery_ack(&descriptor, &source_ack_id)
                        .await
                }
            }
        }
    }

    fn retire_peer_notification_failure_recovery_ack(
        &self,
        descriptor: &ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
        source_ack_id: &str,
    ) -> impl std::future::Future<Output = std::result::Result<(), DesktopError>> + Send + '_ {
        let descriptor = *descriptor;
        let source_ack_id = source_ack_id.to_owned();
        async move {
            match self {
                Self::Radio(radio) => {
                    radio
                        .retire_peer_notification_failure_recovery_ack(&descriptor, &source_ack_id)
                        .await
                }
                Self::Synthetic(radio) => {
                    radio
                        .retire_peer_notification_failure_recovery_ack(&descriptor, &source_ack_id)
                        .await
                }
            }
        }
    }

    // Whether the OS itself answers a subscribe on a characteristic that
    // does not flag notify/indicate (BlueZ StartNotify, finding 98): the
    // default (`false`) would keep a property gate the legacy BlueZ backend
    // never had.
    fn os_answers_unflagged_subscribe(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.os_answers_unflagged_subscribe(),
            Self::Synthetic(radio) => radio.os_answers_unflagged_subscribe(),
        }
    }

    async fn adapter_name(&self) -> std::result::Result<String, DesktopError> {
        match self {
            Self::Radio(radio) => radio.adapter_name().await,
            Self::Synthetic(radio) => radio.adapter_name().await,
        }
    }

    async fn arm_scan_ingress(&self, ingress_epoch: u64) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.arm_scan_ingress(ingress_epoch).await,
            Self::Synthetic(radio) => radio.arm_scan_ingress(ingress_epoch).await,
        }
    }

    async fn retire_scan_ingress(
        &self,
        ingress_epoch: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.retire_scan_ingress(ingress_epoch).await,
            Self::Synthetic(radio) => radio.retire_scan_ingress(ingress_epoch).await,
        }
    }

    async fn fence_scan_ingress(
        &self,
        ingress_epoch: u64,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.fence_scan_ingress(ingress_epoch).await,
            Self::Synthetic(radio) => radio.fence_scan_ingress(ingress_epoch).await,
        }
    }

    async fn start_scan(&self, filter: ScanFilterSpec) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.start_scan(filter).await,
            Self::Synthetic(radio) => radio.start_scan(filter).await,
        }
    }

    async fn stop_scan(&self) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.stop_scan().await,
            Self::Synthetic(radio) => radio.stop_scan().await,
        }
    }

    async fn peers(&self) -> std::result::Result<Vec<PeerSnapshot>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.peers().await,
            Self::Synthetic(radio) => radio.peers().await,
        }
    }

    async fn connect(
        &self,
        peer_id: &str,
        expected_generation: &str,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.connect(peer_id, expected_generation).await,
            Self::Synthetic(radio) => radio.connect(peer_id, expected_generation).await,
        }
    }

    async fn disconnect(&self, peer_id: &str) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.disconnect(peer_id).await,
            Self::Synthetic(radio) => radio.disconnect(peer_id).await,
        }
    }

    async fn disconnect_with_observation(
        &self,
        peer_id: &str,
    ) -> std::result::Result<ubm_desktop::boundary::DisconnectObservation, DesktopError> {
        match self {
            Self::Radio(radio) => radio.disconnect_with_observation(peer_id).await,
            Self::Synthetic(radio) => radio.disconnect_with_observation(peer_id).await,
        }
    }
    fn consume_disconnect_observation(
        &self,
        peer_id: &str,
        observation: &ubm_desktop::boundary::DisconnectObservation,
    ) {
        match self {
            Self::Radio(radio) => radio.consume_disconnect_observation(peer_id, observation),
            Self::Synthetic(radio) => radio.consume_disconnect_observation(peer_id, observation),
        }
    }

    async fn discover(
        &self,
        peer_id: &str,
    ) -> std::result::Result<Vec<ServiceSnapshot>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.discover(peer_id).await,
            Self::Synthetic(radio) => radio.discover(peer_id).await,
        }
    }

    async fn read_characteristic(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
    ) -> std::result::Result<ubm_desktop::CharacteristicRead, DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .read_characteristic(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .read_characteristic(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_characteristic(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
        value: Vec<u8>,
        with_response: bool,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .write_characteristic(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        value,
                        with_response,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .write_characteristic(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        value,
                        with_response,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_descriptor(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
        descriptor_uuid: &str,
        descriptor_occurrence: u64,
    ) -> std::result::Result<Vec<u8>, DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .read_descriptor(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        descriptor_uuid,
                        descriptor_occurrence,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .read_descriptor(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        descriptor_uuid,
                        descriptor_occurrence,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_descriptor(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
        descriptor_uuid: &str,
        descriptor_occurrence: u64,
        value: Vec<u8>,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .write_descriptor(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        descriptor_uuid,
                        descriptor_occurrence,
                        value,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .write_descriptor(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        descriptor_uuid,
                        descriptor_occurrence,
                        value,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_notifications(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
        enable: bool,
        epoch: u64,
        requested: Option<DeliveryMode>,
    ) -> std::result::Result<ObservedDelivery, DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .set_notifications(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        enable,
                        epoch,
                        requested,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .set_notifications(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        enable,
                        epoch,
                        requested,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_notifications_with_preference(
        &self,
        peer_id: &str,
        service_uuid: &str,
        service_occurrence: u64,
        characteristic_uuid: &str,
        characteristic_occurrence: u64,
        enable: bool,
        epoch: u64,
        requested: Option<DeliveryMode>,
        preferred: Option<DeliveryMode>,
    ) -> std::result::Result<ObservedDelivery, DesktopError> {
        match self {
            Self::Radio(radio) => {
                radio
                    .set_notifications_with_preference(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        enable,
                        epoch,
                        requested,
                        preferred,
                    )
                    .await
            }
            Self::Synthetic(radio) => {
                radio
                    .set_notifications_with_preference(
                        peer_id,
                        service_uuid,
                        service_occurrence,
                        characteristic_uuid,
                        characteristic_occurrence,
                        enable,
                        epoch,
                        requested,
                        preferred,
                    )
                    .await
            }
        }
    }

    async fn mtu(&self, peer_id: &str) -> Option<u16> {
        match self {
            Self::Radio(radio) => radio.mtu(peer_id).await,
            Self::Synthetic(radio) => radio.mtu(peer_id).await,
        }
    }

    async fn next_event(&self) -> Option<RadioEvent> {
        match self {
            Self::Radio(radio) => radio.next_event().await,
            Self::Synthetic(radio) => radio.next_event().await,
        }
    }

    async fn close(&self) {
        match self {
            Self::Radio(radio) => radio.close().await,
            Self::Synthetic(radio) => radio.close().await,
        }
    }

    async fn finish_close(&self) -> Vec<DesktopError> {
        match self {
            Self::Radio(radio) => radio.finish_close().await,
            Self::Synthetic(radio) => radio.finish_close().await,
        }
    }

    fn take_close_failures(&self) -> Vec<RadioCloseFailure> {
        match self {
            Self::Radio(radio) => radio.take_close_failures(),
            Self::Synthetic(radio) => radio.take_close_failures(),
        }
    }

    async fn request_priority(
        &self,
        peer_id: &str,
        priority: ubm_desktop::boundary::ConnectionPriority,
    ) -> std::result::Result<bool, DesktopError> {
        match self {
            Self::Radio(radio) => radio.request_priority(peer_id, priority).await,
            Self::Synthetic(radio) => radio.request_priority(peer_id, priority).await,
        }
    }

    fn priority_capability_limitation(
        &self,
    ) -> std::result::Result<Option<&'static str>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.priority_capability_limitation(),
            Self::Synthetic(radio) => radio.priority_capability_limitation(),
        }
    }

    async fn read_rssi(&self, peer_id: &str) -> std::result::Result<i16, DesktopError> {
        match self {
            Self::Radio(radio) => radio.read_rssi(peer_id).await,
            Self::Synthetic(radio) => radio.read_rssi(peer_id).await,
        }
    }

    async fn release_terminal_resources(
        &self,
        peer_id: &str,
    ) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.release_terminal_resources(peer_id).await,
            Self::Synthetic(radio) => radio.release_terminal_resources(peer_id).await,
        }
    }

    async fn connection_phy(
        &self,
        peer_id: &str,
    ) -> std::result::Result<ubm_desktop::ObservedConnectionPhy, DesktopError> {
        match self {
            Self::Radio(radio) => radio.connection_phy(peer_id).await,
            Self::Synthetic(radio) => radio.connection_phy(peer_id).await,
        }
    }

    async fn connection_parameters(
        &self,
        peer_id: &str,
    ) -> std::result::Result<ubm_desktop::boundary::ObservedConnectionParameters, DesktopError>
    {
        match self {
            Self::Radio(radio) => radio.connection_parameters(peer_id).await,
            Self::Synthetic(radio) => radio.connection_parameters(peer_id).await,
        }
    }

    async fn read_effective_mtu(
        &self,
        peer_id: &str,
    ) -> std::result::Result<Option<u16>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.read_effective_mtu(peer_id).await,
            Self::Synthetic(radio) => radio.read_effective_mtu(peer_id).await,
        }
    }

    async fn adapter_state(&self) -> std::result::Result<AdapterPowerState, DesktopError> {
        match self {
            Self::Radio(radio) => radio.adapter_state().await,
            Self::Synthetic(radio) => radio.adapter_state().await,
        }
    }

    // Every capability seam forwards: a default body here would hide a real
    // OS adapter behind `capability.unsupported`.

    async fn adapter_authorization(
        &self,
    ) -> std::result::Result<AdapterAuthorization, DesktopError> {
        match self {
            Self::Radio(radio) => radio.adapter_authorization().await,
            Self::Synthetic(radio) => radio.adapter_authorization().await,
        }
    }

    async fn write_limits(&self, peer_id: &str) -> Option<WriteLimits> {
        match self {
            Self::Radio(radio) => radio.write_limits(peer_id).await,
            Self::Synthetic(radio) => radio.write_limits(peer_id).await,
        }
    }

    async fn observed_write_limit(
        &self,
        peer_id: &str,
        with_response: bool,
    ) -> std::result::Result<u16, DesktopError> {
        match self {
            Self::Radio(radio) => radio.observed_write_limit(peer_id, with_response).await,
            Self::Synthetic(radio) => radio.observed_write_limit(peer_id, with_response).await,
        }
    }

    fn reports_security_changes(&self) -> bool {
        match self {
            Self::Radio(radio) => radio.reports_security_changes(),
            Self::Synthetic(radio) => radio.reports_security_changes(),
        }
    }

    async fn security_state(
        &self,
        peer_id: &str,
    ) -> std::result::Result<SecurityState, DesktopError> {
        match self {
            Self::Radio(radio) => radio.security_state(peer_id).await,
            Self::Synthetic(radio) => radio.security_state(peer_id).await,
        }
    }

    async fn pair(&self, peer_id: &str) -> std::result::Result<PairOutcome, DesktopError> {
        match self {
            Self::Radio(radio) => radio.pair(peer_id).await,
            Self::Synthetic(radio) => radio.pair(peer_id).await,
        }
    }

    async fn cancel_pairing(&self, peer_id: &str) -> std::result::Result<(), DesktopError> {
        match self {
            Self::Radio(radio) => radio.cancel_pairing(peer_id).await,
            Self::Synthetic(radio) => radio.cancel_pairing(peer_id).await,
        }
    }

    async fn unpair(&self, peer_id: &str) -> std::result::Result<UnpairOutcome, DesktopError> {
        match self {
            Self::Radio(radio) => radio.unpair(peer_id).await,
            Self::Synthetic(radio) => radio.unpair(peer_id).await,
        }
    }

    async fn resolve_address(
        &self,
        address: &str,
        address_type: AddressType,
    ) -> std::result::Result<String, DesktopError> {
        match self {
            Self::Radio(radio) => radio.resolve_address(address, address_type).await,
            Self::Synthetic(radio) => radio.resolve_address(address, address_type).await,
        }
    }

    async fn address_type(
        &self,
        peer_id: &str,
    ) -> std::result::Result<Option<AddressType>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.address_type(peer_id).await,
            Self::Synthetic(radio) => radio.address_type(peer_id).await,
        }
    }

    async fn write_without_response_ready(
        &self,
        peer_id: &str,
    ) -> std::result::Result<bool, DesktopError> {
        match self {
            Self::Radio(radio) => radio.write_without_response_ready(peer_id).await,
            Self::Synthetic(radio) => radio.write_without_response_ready(peer_id).await,
        }
    }

    async fn characteristic_access(
        &self,
        peer_id: &str,
    ) -> std::result::Result<HashMap<InstanceKey, CharacteristicAccess>, DesktopError> {
        match self {
            Self::Radio(radio) => radio.characteristic_access(peer_id).await,
            Self::Synthetic(radio) => radio.characteristic_access(peer_id).await,
        }
    }
}

/// Counts cross as `u32` (exact in JS); occurrences never approach the
/// ceiling, and the conversion fails closed instead of wrapping.
fn count_wire(value: u64, operation: &'static str) -> std::result::Result<u32, DispatchError> {
    u32::try_from(value).map_err(|_| overflow_error(operation))
}

/// Operation budget for one JS call: `timeoutMs` becomes the caller budget,
/// measured from the moment the call reached Rust. Absent means the caller
/// gave no budget, so the central's named liveness backstop bounds the
/// operation (`LIVENESS_OP` / `LIVENESS_CLEANUP` / `LIVENESS_SCAN_START`),
/// never an invented caller deadline.
fn budget_of(timeout_ms: Option<u32>) -> Budget {
    timeout_ms.map_or_else(Budget::unbounded, |ms| Budget::from_ms(u64::from(ms)))
}

fn scan_stop_wire(stop: ScanStop) -> String {
    match stop {
        ScanStop::Stopped => "stopped".to_owned(),
        ScanStop::NotActive => "not-active".to_owned(),
    }
}

/// The platform family this binary's radio speaks, fixed at compile time.
/// btleplug selects CoreBluetooth, WinRT or BlueZ by target OS; the name is
/// what the JS provider asked for, so a mismatch is caught before any radio.
const fn compiled_platform() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("corebluetooth")
    } else if cfg!(target_os = "windows") {
        Some("winrt")
    } else if cfg!(target_os = "linux") {
        Some("bluez")
    } else {
        None
    }
}

/// Refuse a platform the binary does not drive: a darwin addon never opens
/// CoreBluetooth while the caller believes it is BlueZ (PR210-29).
fn check_platform(platform: &str) -> std::result::Result<(), DispatchError> {
    if !matches!(platform, "bluez" | "corebluetooth" | "winrt") {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.open.platform",
            format!("unknown platform {platform:?} (bluez, corebluetooth, winrt)"),
        ));
    }
    match compiled_platform() {
        Some(compiled) if compiled == platform => Ok(()),
        compiled => Err(DispatchError::new(
            BleErrorCode::CapabilityUnavailable.as_str(),
            BleErrorDomain::Platform.as_str(),
            "dispatch.open.platform",
            format!(
                "platform {platform:?} requested; this binary drives {}",
                compiled.unwrap_or("no desktop radio")
            ),
        )),
    }
}

fn scan_duplicate_policy(
    value: Option<&str>,
) -> std::result::Result<ScanDuplicatePolicy, DispatchError> {
    match value {
        None => Ok(ScanDuplicatePolicy::All),
        Some(text) => ScanDuplicatePolicy::from_str(text).ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Scan.as_str(),
                "dispatch.scan-duplicate-policy",
                format!("unknown duplicate policy {text:?} (all, first, merged)"),
            )
        }),
    }
}

/// The per-OS admission a desktop platform's legacy backend applied
/// (`bluez` had none beyond lifecycle).
fn platform_admission(os: DesktopOs) -> AdmissionPolicy {
    match os {
        DesktopOs::MacOs => AdmissionPolicy::CoreBluetooth,
        DesktopOs::Windows => AdmissionPolicy::WinRt,
        DesktopOs::Linux => AdmissionPolicy::LifecycleOnly,
    }
}

fn parse_adapter_power(
    value: &str,
    operation: &'static str,
) -> std::result::Result<AdapterPowerState, DispatchError> {
    match value {
        "powered-on" => Ok(AdapterPowerState::PoweredOn),
        "powered-off" => Ok(AdapterPowerState::PoweredOff),
        "resetting" => Ok(AdapterPowerState::Resetting),
        "unsupported" => Ok(AdapterPowerState::Unsupported),
        "unauthorized" => Ok(AdapterPowerState::Unauthorized),
        "unknown" => Ok(AdapterPowerState::Unknown),
        other => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            operation,
            format!("unknown adapter state {other:?}"),
        )),
    }
}

fn parse_loss_cause(value: &str) -> std::result::Result<AdapterLossCause, DispatchError> {
    match value {
        "powered-off" => Ok(AdapterLossCause::PoweredOff),
        "resetting" => Ok(AdapterLossCause::Resetting),
        "unsupported" => Ok(AdapterLossCause::Unsupported),
        "unauthorized" => Ok(AdapterLossCause::Unauthorized),
        "removed" => Ok(AdapterLossCause::Removed),
        "daemon-restarted" => Ok(AdapterLossCause::DaemonRestarted),
        "source-observation-overflow" => Ok(AdapterLossCause::SourceObservationOverflow),
        other => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.stage-adapter-reset",
            format!("unknown adapter loss cause {other:?}"),
        )),
    }
}

fn adapter_reset_wire(
    event: AdapterResetEvent,
) -> std::result::Result<AdapterResetEventInfo, DispatchError> {
    const OP: &str = "dispatch.take-adapter-reset-event";
    let tuple = |tuple: &ubm_core::contracts::AttachmentTuple| AttachmentTupleInfo {
        attachment_id: tuple.attachment_id().as_str().to_owned(),
        backend_instance_id: tuple.backend_instance_id().as_str().to_owned(),
        backend_generation: tuple.backend_generation().as_str().to_owned(),
        adapter_id: tuple.adapter_id().as_str().to_owned(),
        adapter_generation: tuple.adapter_generation().as_str().to_owned(),
    };
    Ok(AdapterResetEventInfo {
        kind: "reset".to_owned(),
        sequence: Some(number_wire(event.sequence, OP)?),
        power: event.power.map(|power| power.as_str().to_owned()),
        adapter_sequence: event
            .adapter_sequence
            .map(|sequence| number_wire(sequence, OP))
            .transpose()?,
        cause: Some(event.cause.as_str().to_owned()),
        previous: Some(tuple(&event.previous)),
        current: Some(tuple(&event.current)),
        cancelled_operations: Some(number_wire(event.cancelled_operations as u64, OP)?),
        ended_scan: event.ended_scan.map(|id| id.as_str().to_owned()),
        released_links: Some(event.released_links),
        ended_subscriptions: Some(number_wire(event.ended_subscriptions as u64, OP)?),
        release_failures: Some(
            event
                .release_failures
                .into_iter()
                .map(|error| DispatchError::from(error).wire_message())
                .collect(),
        ),
        missed: None,
    })
}

fn delivery_mode(mode: Option<&str>) -> std::result::Result<Option<DeliveryMode>, DispatchError> {
    match mode {
        None => Ok(None),
        Some("notification") => Ok(Some(DeliveryMode::Notification)),
        Some("indication") => Ok(Some(DeliveryMode::Indication)),
        Some(other) => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.delivery-mode",
            format!("unknown delivery mode {other:?}"),
        )),
    }
}

fn lifecycle_kind_wire(kind: LifecycleKind) -> (&'static str, Option<bool>) {
    match kind {
        LifecycleKind::LinkLost => ("link-lost", None),
        LifecycleKind::Released { requested } => ("released", Some(requested)),
        LifecycleKind::ServicesChanged => ("services-changed", None),
        LifecycleKind::AdapterLost => ("adapter-lost", None),
        LifecycleKind::HostReset => ("host-reset", None),
    }
}

/// `u64` sequences and counts cross as JS numbers: exact to 2^53, and the
/// conversion fails closed beyond it instead of rounding.
fn number_wire(value: u64, operation: &'static str) -> std::result::Result<i64, DispatchError> {
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    if value > MAX_SAFE_INTEGER {
        return Err(overflow_error(operation));
    }
    i64::try_from(value).map_err(|_| overflow_error(operation))
}

/// Open a central on the shared desktop executor (`DesktopCentral::open`'s
/// contract): its event loop and the radio's forwarders must outlive napi's
/// own runtime, which is torn down during environment cleanup.
async fn open_on_desktop_runtime<F>(open: F) -> Result<DesktopCentral<DispatchRadio>>
where
    F: std::future::Future<
            Output = std::result::Result<DesktopCentral<DispatchRadio>, DesktopError>,
        > + Send
        + 'static,
{
    desktop_runtime()
        .spawn(open)
        .await
        .map_err(|join| {
            to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvariantViolation.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.open",
                format!("open task failed: {join}"),
            ))
        })?
        .map_err(|error| to_napi(DispatchError::from(error)))
}

/// Trusted host attestation; never inferred from daemon introspection.
#[napi(object)]
pub struct ConnectionPolicyOptions {
    pub mode: String,
    #[napi(js_name = "daemonUniqueOwner")]
    pub daemon_unique_owner: String,
}

/// `UbmCentral.open` arguments. `platform` names the expected radio family;
/// `adapterId` selects an OS adapter by its `listAdapters` label.
#[napi(object)]
pub struct OpenOptions {
    pub owner: String,
    pub platform: String,
    #[napi(js_name = "adapterId")]
    pub adapter_id: Option<String>,
    /// BlueZ D-Bus bus (`system` default / `session`); a bus this build
    /// cannot reach is `capability.unsupported`, never replaced.
    #[napi(js_name = "bluezBus")]
    pub bluez_bus: Option<String>,
    #[napi(js_name = "connectionPolicy")]
    pub connection_policy: Option<ConnectionPolicyOptions>,
    /// The host will install a privileged pairing-generation controller
    /// ([`UbmCentral::install_pairing_generation_controller`]): registers
    /// `security:pairing-generation` where an OS adapter can hold it.
    #[napi(js_name = "pairingGeneration")]
    pub pairing_generation: Option<bool>,
    /// Explicit trusted main-process directory for raw native failure
    /// evidence. Absent means no native spill store is configured.
    #[napi(js_name = "failureEvidenceDirectory")]
    pub failure_evidence_directory: Option<String>,
    #[napi(js_name = "failureEvidenceMaxBytes")]
    pub failure_evidence_max_bytes: Option<String>,
    /// Trusted host-selected private directory and budget for durable terminal
    /// evidence. This surface is deliberately absent from renderer IPC: the
    /// Node/Electron-main host chooses the directory before a radio opens.
    #[napi(js_name = "terminalEvidenceDirectory")]
    pub terminal_evidence_directory: Option<String>,
    #[napi(js_name = "terminalEvidenceMaxBytes")]
    pub terminal_evidence_max_bytes: Option<String>,
}

fn parse_connection_policy(
    value: Option<ConnectionPolicyOptions>,
    platform: &str,
) -> std::result::Result<Option<ubm_desktop::boundary::BluezConnectionPolicy>, DispatchError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if platform != "bluez" || value.mode != "le-bearer" {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.connection-policy",
            "only BlueZ le-bearer policy is supported",
        ));
    }
    let policy = ubm_desktop::boundary::BluezConnectionPolicy::LeBearer {
        daemon_unique_owner: value.daemon_unique_owner,
    };
    policy.validate().map_err(DispatchError::from)?;
    Ok(Some(policy))
}

fn parse_bluez_bus(value: Option<&str>) -> std::result::Result<BluezBus, DispatchError> {
    match value {
        None | Some("system") => Ok(BluezBus::System),
        Some("session") => Ok(BluezBus::Session),
        Some(other) => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.bluez-bus",
            format!("unknown bus {other:?} (system, session)"),
        )),
    }
}

fn parse_generation(value: &str) -> std::result::Result<PairingGeneration, String> {
    match value {
        "legacy-only" => Ok(PairingGeneration::LegacyOnly),
        "enabled" => Ok(PairingGeneration::Enabled),
        "required" => Ok(PairingGeneration::Required),
        other => Err(format!(
            "controller returned an unknown generation {other:?}"
        )),
    }
}

/// The host's privileged pairing-generation operations (JS `read` / `set`)
/// behind the core's [`PairingGenerationController`]. The package never
/// escalates: these run only because the host supplied them.
struct JsGenerationController {
    read: ThreadsafeFunction<String, ErrorStrategy::Fatal>,
    set: ThreadsafeFunction<(String, String), ErrorStrategy::Fatal>,
}

impl PairingGenerationController for JsGenerationController {
    fn read<'a>(&'a self, adapter_id: &'a str) -> ControllerFuture<'a, PairingGeneration> {
        let adapter = adapter_id.to_owned();
        Box::pin(async move {
            let pending: Promise<String> = self
                .read
                .call_async(adapter)
                .await
                .map_err(|error| format!("controller read did not start: {error}"))?;
            let value = pending
                .await
                .map_err(|error| format!("controller read rejected: {error}"))?;
            parse_generation(&value)
        })
    }

    fn set<'a>(
        &'a self,
        adapter_id: &'a str,
        generation: PairingGeneration,
    ) -> ControllerFuture<'a, ()> {
        let args = (adapter_id.to_owned(), generation.as_str().to_owned());
        Box::pin(async move {
            let pending: Promise<()> = self
                .set
                .call_async(args)
                .await
                .map_err(|error| format!("controller set did not start: {error}"))?;
            pending
                .await
                .map(|_| ())
                .map_err(|error| format!("controller set rejected: {error}"))
        })
    }
}

/// Synthetic central options: `pairingGeneration` registers
/// `security:pairing-generation` as a host controller would.
#[napi(object)]
pub struct SyntheticOptions {
    #[napi(js_name = "pairingGeneration")]
    pub pairing_generation: Option<bool>,
    /// The desktop platform whose capability rows the synthetic central
    /// registers (default: this build's OS), so a hardware-free test of one
    /// platform's provider runs under that platform's truth on any host.
    pub platform: Option<String>,
    /// Test-only equivalent of the trusted production host configuration.
    #[napi(js_name = "terminalEvidenceDirectory")]
    pub terminal_evidence_directory: Option<String>,
    #[napi(js_name = "terminalEvidenceMaxBytes")]
    pub terminal_evidence_max_bytes: Option<String>,
}

#[napi(object)]
pub struct TerminalEvidenceScopeInput {
    #[napi(js_name = "managerId")]
    pub manager_id: String,
    #[napi(js_name = "operationId")]
    pub operation_id: String,
    pub incarnation: String,
}

#[napi(object)]
pub struct TerminalEvidenceReserveOptions {
    pub producer: String,
    #[napi(js_name = "maximumBytes")]
    pub maximum_bytes: String,
    #[napi(js_name = "formatVersion")]
    pub format_version: u32,
    pub scope: TerminalEvidenceScopeInput,
    /// Lossless JavaScript UTF-16 scope sidecar. It is present only when a
    /// scope contains an unpaired surrogate; ordinary scalar scopes retain
    /// their established ledger identity.
    #[napi(js_name = "scopeUtf16le")]
    pub scope_utf16le: Option<Buffer>,
}

#[napi(object)]
pub struct TerminalEvidenceReservationInfo {
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "maximumBytes")]
    pub maximum_bytes: String,
}

#[napi(object)]
pub struct TerminalEvidenceCommitOptions {
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "canonicalBytes")]
    pub canonical_bytes: Buffer,
    pub digest: String,
}

#[napi(object)]
pub struct TerminalEvidenceCommitInfo {
    pub kind: String,
    pub reason: Option<String>,
    #[napi(js_name = "ref")]
    pub reference: Option<String>,
    #[napi(js_name = "byteLength")]
    pub byte_length: Option<String>,
    pub digest: Option<String>,
    #[napi(js_name = "formatVersion")]
    pub format_version: Option<u32>,
    pub durability: Option<String>,
}

/// A committed source-terminal receipt. This deliberately includes the
/// inferred producer and immutable scope: the JS core rejects a receipt that
/// merely points at valid bytes for another source incarnation.
#[napi(object)]
pub struct TerminalEvidenceReceiptInfo {
    pub producer: String,
    #[napi(js_name = "ref")]
    pub reference: String,
    #[napi(js_name = "byteLength")]
    pub byte_length: String,
    pub digest: String,
    #[napi(js_name = "formatVersion")]
    pub format_version: u32,
    pub durability: String,
    pub scope: TerminalEvidenceScopeInput,
    /// Exact JavaScript scope units when this row used the exceptional raw
    /// identity. Consumers reconstruct these before comparing/replaying the
    /// scope; omitted legacy scalar rows keep their original representation.
    #[napi(js_name = "scopeUtf16le")]
    pub scope_utf16le: Option<Buffer>,
}

#[napi(object)]
pub struct TerminalEvidenceReadInfo {
    pub kind: String,
    #[napi(js_name = "canonicalBytes")]
    pub canonical_bytes: Option<Buffer>,
    pub digest: Option<String>,
}

/// Claims are selected by the trusted host's recovery entry. They are not
/// renderer-provided IPC fields: the ledger verifies that the opaque ref was
/// minted for this exact producer and recovery recipient before retirement.
#[napi(object)]
pub struct TerminalEvidenceRecoveryAcknowledgeOptions {
    #[napi(js_name = "ref")]
    pub reference: String,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "leaseId")]
    pub lease_id: String,
    pub producer: String,
    pub recipient: String,
}

#[napi(object)]
pub struct TerminalEvidenceRecoveredCommitOptions {
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "leaseId")]
    pub lease_id: String,
    #[napi(js_name = "canonicalBytes")]
    pub canonical_bytes: Buffer,
    pub digest: String,
}

#[napi(object)]
pub struct TerminalEvidenceRecoverOptions {
    pub producer: String,
    pub recipient: String,
    #[napi(js_name = "leaseId")]
    pub lease_id: String,
}

#[napi(object)]
pub struct TerminalEvidenceRecoverableInfo {
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    pub producer: String,
    #[napi(js_name = "scopeUtf16le")]
    pub scope_utf16le: Option<Buffer>,
    #[napi(js_name = "byteLength")]
    pub byte_length: Option<String>,
    pub digest: Option<String>,
    #[napi(js_name = "formatVersion")]
    pub format_version: Option<u32>,
    #[napi(js_name = "ref")]
    pub reference: Option<String>,
    pub state: String,
    #[napi(js_name = "canonicalBytes")]
    pub canonical_bytes: Buffer,
}

#[napi(object)]
pub struct TerminalEvidenceRecoverablePageInfo {
    pub entries: Vec<TerminalEvidenceRecoverableInfo>,
    pub busy: bool,
}

fn terminal_evidence_recoverable_info(
    entry: ubm_desktop::terminal_evidence_ledger::RecoverableTerminalEvidence,
) -> TerminalEvidenceRecoverableInfo {
    TerminalEvidenceRecoverableInfo {
        reservation_id: entry.reservation_id,
        producer: entry.scope.producer,
        scope_utf16le: entry.scope.scope_utf16le.map(Buffer::from),
        byte_length: entry.byte_length.map(|value| value.to_string()),
        digest: Some(terminal_digest_hex(entry.digest.unwrap_or_else(|| {
            sha2::Sha256::digest(&entry.canonical_bytes).into()
        }))),
        format_version: Some(u32::from(entry.format_version.unwrap_or(1))),
        reference: entry.reference,
        state: match entry.state {
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceRecoveryState::Staged => {
                "staged".to_owned()
            }
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceRecoveryState::Committed => {
                "committed".to_owned()
            }
        },
        canonical_bytes: Buffer::from(entry.canonical_bytes),
    }
}

fn parse_terminal_evidence_maximum(
    value: &str,
    operation: &'static str,
) -> std::result::Result<u64, DispatchError> {
    let maximum = value.parse::<u64>().map_err(|_| {
        DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "maximumBytes must be a positive decimal u64",
        )
    })?;
    if maximum == 0 {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "maximumBytes must be positive",
        ));
    }
    Ok(maximum)
}

fn terminal_digest(
    value: &str,
    operation: &'static str,
) -> std::result::Result<[u8; 32], DispatchError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "digest must be 64 lowercase hexadecimal characters",
        ));
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).map_err(|_| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "digest must be hexadecimal",
            )
        })?;
    }
    Ok(digest)
}

fn terminal_digest_hex(digest: [u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn terminal_evidence_error(
    failure: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError,
    operation: &'static str,
) -> DispatchError {
    use ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError;
    match failure {
        TerminalEvidenceError::Quota => DispatchError::new(
            BleErrorCode::StreamQuota.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence quota exhausted",
        ),
        TerminalEvidenceError::Busy => DispatchError::new(
            BleErrorCode::PlatformFailure.as_str(),
            BleErrorDomain::Platform.as_str(),
            operation,
            "terminal evidence storage is busy",
        ),
        TerminalEvidenceError::Missing | TerminalEvidenceError::Unresolved => DispatchError::new(
            BleErrorCode::LifecycleInvalidState.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence reservation is unavailable",
        ),
        TerminalEvidenceError::NotStaged => DispatchError::new(
            BleErrorCode::LifecycleInvalidState.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence is not staged; retain source authority and retry staging",
        ),
        TerminalEvidenceError::Invalid(_) | TerminalEvidenceError::Conflict => DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence record conflicts with its reservation",
        ),
        TerminalEvidenceError::Corrupt | TerminalEvidenceError::Storage(_) => DispatchError::new(
            BleErrorCode::PlatformFailure.as_str(),
            BleErrorDomain::Platform.as_str(),
            operation,
            "terminal evidence storage failed",
        ),
    }
}

fn open_terminal_evidence_ledger(
    directory: Option<&str>,
    maximum: Option<&str>,
    operation: &'static str,
) -> std::result::Result<
    Option<Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>>,
    DispatchError,
> {
    match (directory, maximum) {
        (None, None) => Ok(None),
        (Some(directory), Some(maximum)) if !directory.is_empty() => {
            let maximum = parse_terminal_evidence_maximum(maximum, operation)?;
            let path = Path::new(directory).join("terminal-evidence-v1.sqlite");
            let ledger =
                ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger::open(&path, maximum)
                    .map_err(|error| terminal_evidence_error(error, operation))?;
            Ok(Some(Arc::new(ledger)))
        }
        _ => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence directory and byte limit must be supplied together",
        )),
    }
}

fn register_macos(core: &mut ubm_core::central::Central) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::MacOs), false)
}
fn register_windows(core: &mut ubm_core::central::Central) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::Windows), false)
}
fn register_linux(core: &mut ubm_core::central::Central) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::Linux), false)
}
fn register_macos_generation(
    core: &mut ubm_core::central::Central,
) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::MacOs), true)
}
fn register_windows_generation(
    core: &mut ubm_core::central::Central,
) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::Windows), true)
}
fn register_linux_generation(
    core: &mut ubm_core::central::Central,
) -> std::result::Result<(), CoreError> {
    ubm_desktop::register_desktop_capabilities_for(core, Some(DesktopOs::Linux), true)
}

type RegisterCapabilities =
    fn(&mut ubm_core::central::Central) -> std::result::Result<(), CoreError>;

fn synthetic_registration(
    platform: Option<&str>,
    pairing_generation: bool,
) -> std::result::Result<RegisterCapabilities, DispatchError> {
    let os = match platform {
        None => DesktopOs::current(),
        Some(name) => Some(desktop_os(name)?),
    };
    Ok(match (os, pairing_generation) {
        (Some(DesktopOs::MacOs), false) => register_macos,
        (Some(DesktopOs::Windows), false) => register_windows,
        (Some(DesktopOs::Linux), false) => register_linux,
        (Some(DesktopOs::MacOs), true) => register_macos_generation,
        (Some(DesktopOs::Windows), true) => register_windows_generation,
        (Some(DesktopOs::Linux), true) => register_linux_generation,
        (None, false) => ubm_desktop::register_desktop_capabilities,
        (None, true) => ubm_desktop::register_desktop_capabilities_with_pairing_generation,
    })
}

/// One OS adapter listing: its label, or the error the OS returned while
/// reading it (never a synthesized label).
#[napi(object)]
pub struct AdapterListingInfo {
    pub index: u32,
    pub label: Option<String>,
    pub error: Option<String>,
    /// The OS's descriptive name, when it gives one.
    #[napi(js_name = "displayName")]
    pub display_name: Option<String>,
    /// Whether an unnamed open selects this adapter.
    pub default: bool,
    /// Windows: `packaged` / `unpackaged` (the legacy per-adapter
    /// `deployment`); absent elsewhere.
    pub deployment: Option<String>,
}

/// `scan.start` arguments.
#[napi(object)]
pub struct ScanOptions {
    pub owner: String,
    pub service_uuids: Option<Vec<String>>,
    /// `all` (default) / `first` / `merged`: the OS duplicate filter the
    /// radio applies (finding 63/64).
    #[napi(js_name = "duplicatePolicy")]
    pub duplicate_policy: Option<String>,
    /// The local-name prefix the OS filter narrows by (BlueZ
    /// `SetDiscoveryFilter` `Pattern`, finding 89); the caller's software
    /// match stays the final filter. Absent: no OS name filter.
    #[napi(js_name = "localNamePrefix")]
    pub local_name_prefix: Option<String>,
    pub winrt_scanning_mode: Option<String>,
    pub winrt_allow_extended_advertisements: Option<bool>,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
    /// Opaque scope of the reservation the trusted host acquired before it
    /// asks the radio to activate this source.  The producer is inferred from
    /// this entrypoint; JavaScript never supplies a reservation id.
    #[napi(js_name = "terminalEvidenceScope")]
    pub terminal_evidence_scope: Option<TerminalEvidenceScopeInput>,
    /// Exact UTF-16 sidecar for `terminalEvidenceScope`; see the reservation
    /// counterpart. This must match the already-reserved scope exactly.
    #[napi(js_name = "terminalEvidenceScopeUtf16le")]
    pub terminal_evidence_scope_utf16le: Option<Buffer>,
    /// The trusted provider's public terminal operation identity. Native
    /// source publication uses it to stage exactly the same canonical bytes
    /// that the provider will expose after an OS-ended scan.
    #[napi(js_name = "terminalEvidenceOperation")]
    pub terminal_evidence_operation: Option<String>,
}

/// `scan.stop` / cleanup arguments: an optional budget and ticket.
#[napi(object)]
pub struct AcquiredGattStageOptions {
    pub write: bool,
    pub notify: bool,
    pub mtu: u32,
}

#[napi(object)]
pub struct ControlOptions {
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct ConnectedPeersOptions {
    pub services: Vec<String>,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct DirectoryPeerInfo {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub name: Either<String, Null>,
    pub connection: String,
}

#[napi(object)]
pub struct StageDirectoryPeer {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub name: Option<String>,
}

impl From<ubm_desktop::DirectoryPeer> for DirectoryPeerInfo {
    fn from(peer: ubm_desktop::DirectoryPeer) -> Self {
        Self {
            peer_id: peer.peer_id,
            name: peer.name.map_or(Either::B(Null), Either::A),
            connection: peer.connection.to_owned(),
        }
    }
}

/// Live scan session: the core op id backing it.
#[napi(object)]
#[derive(Debug)]
pub struct ScanSessionInfo {
    #[napi(js_name = "operationId")]
    pub operation_id: String,
}

/// One manufacturer-data section, payload bytes verbatim.
#[napi(object)]
pub struct ManufacturerDataInfo {
    #[napi(js_name = "companyId")]
    pub company_id: u32,
    pub payload: Buffer,
}

/// One characteristic read: the value and what the radio says it is
/// (`read-response` | `read-or-notification`).
#[napi(object)]
pub struct ReadInfo {
    pub value: Buffer,
    pub provenance: String,
}

/// One service-data section, payload bytes verbatim.
#[napi(object)]
pub struct ServiceDataInfo {
    pub uuid: String,
    pub payload: Buffer,
}

/// One queued scan observation (F22 fact set, verbatim).
#[napi(object)]
pub struct AdvertisementInfo {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub address: Option<String>,
    #[napi(js_name = "addressType")]
    pub address_type: Either<String, Null>,
    pub rssi: Option<i32>,
    #[napi(js_name = "localName")]
    pub local_name: Option<String>,
    #[napi(js_name = "serviceUuids")]
    pub service_uuids: Vec<String>,
    #[napi(js_name = "manufacturerData")]
    pub manufacturer_data: Vec<ManufacturerDataInfo>,
    #[napi(js_name = "serviceData")]
    pub service_data: Vec<ServiceDataInfo>,
    #[napi(js_name = "txPower")]
    pub tx_power: Option<i32>,
    /// Solicited service UUIDs (`null` = not carried / not reported).
    #[napi(js_name = "solicitedServiceUuids")]
    pub solicited_service_uuids: Option<Vec<String>>,
    /// Overflow-area service UUIDs (`null` = not carried / not reported).
    #[napi(js_name = "overflowServiceUuids")]
    pub overflow_service_uuids: Option<Vec<String>>,
    /// Whether the advertisement is connectable (`null` = not reported).
    pub connectable: Option<bool>,
    /// What the observation is: `advertisement` (this one advertisement's
    /// own data) or `device-state` (the OS's merged device state).
    pub source: String,
}

/// Process-wide OS-adapter failure counts (never silent: each is also
/// logged by the core).
#[napi(object)]
pub struct OsAdapterFailuresInfo {
    #[napi(js_name = "linkStateRelease")]
    pub link_state_release: i64,
    #[napi(js_name = "eventDrops")]
    pub event_drops: i64,
    #[napi(js_name = "watchFailures")]
    pub watch_failures: i64,
    /// Sightings whose data the OS could not return (finding 122).
    #[napi(js_name = "advertisementReadFailures")]
    pub advertisement_read_failures: i64,
}

/// One observation of the live scan (finding 121): the scan it belongs to
/// and how long ago the core received it from the radio.
#[napi(object)]
pub struct ScanObservationInfo {
    pub advertisement: AdvertisementInfo,
    #[napi(js_name = "scanOperationId")]
    pub scan_operation_id: String,
    /// Milliseconds since the core received the sighting (measured at take).
    #[napi(js_name = "ageMs")]
    pub age_ms: f64,
}

fn advertisement_info(snapshot: &PeerSnapshot) -> AdvertisementInfo {
    AdvertisementInfo {
        peer_id: snapshot.id.clone(),
        address: snapshot.address.clone(),
        address_type: snapshot
            .extras
            .address_type
            .map(|kind| Either::A(kind.as_str().to_owned()))
            .unwrap_or(Either::B(Null)),
        rssi: snapshot.rssi.map(i32::from),
        local_name: snapshot.local_name.clone(),
        service_uuids: snapshot.service_uuids.clone(),
        manufacturer_data: snapshot
            .manufacturer_data
            .iter()
            .map(|section| ManufacturerDataInfo {
                company_id: u32::from(section.company_id),
                payload: Buffer::from(section.payload.clone()),
            })
            .collect(),
        service_data: snapshot
            .service_data
            .iter()
            .map(|section| ServiceDataInfo {
                uuid: section.uuid.clone(),
                payload: Buffer::from(section.payload.clone()),
            })
            .collect(),
        tx_power: snapshot.tx_power_level.map(i32::from),
        solicited_service_uuids: snapshot.extras.solicited_service_uuids.clone(),
        overflow_service_uuids: snapshot.extras.overflow_service_uuids.clone(),
        connectable: snapshot.extras.connectable,
        source: snapshot.extras.source.as_str().to_owned(),
    }
}

/// `connection.connect` arguments.
#[napi(object)]
pub struct ConnectOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// Connection handle: session peer key plus core generation.
#[napi(object)]
pub struct ConnectionInfo {
    #[napi(js_name = "peerKey")]
    pub peer_key: String,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
}

/// Lease-scoped connection arguments (disconnect, discover, RSSI).
#[napi(object)]
pub struct LeaseOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// Parameters distinguish a snapshot from observation-source acquisition.
#[napi(object)]
pub struct ConnectionParameterOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
    #[napi(js_name = "observationWatch")]
    pub observation_watch: Option<bool>,
}

/// Discovery report: the paths the whole snapshot registered. A snapshot
#[napi(object)]
pub struct PriorityOptions {
    pub peer_id: String,
    pub lease: String,
    pub priority: String,
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// Discovery report: the paths the whole snapshot registered. A snapshot
/// registers whole or the discovery fails with a typed error (finding 95);
/// no entry is ever skipped.
#[napi(object)]
pub struct DiscoveryInfo {
    #[napi(js_name = "pathsRegistered")]
    pub paths_registered: u32,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    #[napi(js_name = "databaseGeneration")]
    pub database_generation: Option<String>,
}

/// One registered discovery path in the current snapshot.
#[napi(object)]
pub struct PathInfo {
    pub service_primary: Option<bool>,
    pub included_services: Option<Vec<IncludedServiceInfo>>,
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: u32,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: Option<String>,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: Option<u32>,
    #[napi(js_name = "descriptorUuid")]
    pub descriptor_uuid: Option<String>,
    #[napi(js_name = "descriptorOccurrence")]
    pub descriptor_occurrence: Option<u32>,
    pub properties: u32,
    /// Characteristic facts beyond the five property bits, when the radio
    /// reports them for this platform (`null` otherwise; each field `null`
    /// when the OS does not report that fact — never `false`).
    pub access: Option<CharacteristicAccessInfo>,
    /// Service-level restriction. `null` is an open service or a
    /// characteristic/descriptor path. `os-reserved` and `access-denied`
    /// keep the service identity.
    #[napi(js_name = "serviceAccess")]
    pub service_access: Option<String>,
}

#[napi(object)]
pub struct IncludedServiceInfo {
    pub uuid: String,
    pub occurrence: u32,
}

/// Wire form of [`CharacteristicAccess`].
#[napi(object)]
pub struct CharacteristicAccessInfo {
    pub broadcast: Option<bool>,
    #[napi(js_name = "authenticatedSignedWrites")]
    pub authenticated_signed_writes: Option<bool>,
    #[napi(js_name = "extendedProperties")]
    pub extended_properties: Option<bool>,
    #[napi(js_name = "reliableWrite")]
    pub reliable_write: Option<bool>,
    #[napi(js_name = "writableAuxiliaries")]
    pub writable_auxiliaries: Option<bool>,
    #[napi(js_name = "encryptRead")]
    pub encrypt_read: Option<bool>,
    #[napi(js_name = "encryptWrite")]
    pub encrypt_write: Option<bool>,
    #[napi(js_name = "encryptAuthenticatedRead")]
    pub encrypt_authenticated_read: Option<bool>,
    #[napi(js_name = "encryptAuthenticatedWrite")]
    pub encrypt_authenticated_write: Option<bool>,
    #[napi(js_name = "secureRead")]
    pub secure_read: Option<bool>,
    #[napi(js_name = "secureWrite")]
    pub secure_write: Option<bool>,
    pub authorize: Option<bool>,
}

fn access_info(access: &CharacteristicAccess) -> CharacteristicAccessInfo {
    CharacteristicAccessInfo {
        broadcast: access.broadcast,
        authenticated_signed_writes: access.authenticated_signed_writes,
        extended_properties: access.extended_properties,
        reliable_write: access.reliable_write,
        writable_auxiliaries: access.writable_auxiliaries,
        encrypt_read: access.encrypt_read,
        encrypt_write: access.encrypt_write,
        encrypt_authenticated_read: access.encrypt_authenticated_read,
        encrypt_authenticated_write: access.encrypt_authenticated_write,
        secure_read: access.secure_read,
        secure_write: access.secure_write,
        authorize: access.authorize,
    }
}

fn access_of(info: &CharacteristicAccessInfo) -> CharacteristicAccess {
    CharacteristicAccess {
        broadcast: info.broadcast,
        authenticated_signed_writes: info.authenticated_signed_writes,
        extended_properties: info.extended_properties,
        reliable_write: info.reliable_write,
        writable_auxiliaries: info.writable_auxiliaries,
        encrypt_read: info.encrypt_read,
        encrypt_write: info.encrypt_write,
        encrypt_authenticated_read: info.encrypt_authenticated_read,
        encrypt_authenticated_write: info.encrypt_authenticated_write,
        secure_read: info.secure_read,
        secure_write: info.secure_write,
        authorize: info.authorize,
    }
}

fn path_info(
    path: &DiscoveredPath,
    operation: &'static str,
) -> std::result::Result<PathInfo, DispatchError> {
    let characteristic_occurrence = path
        .characteristic_occurrence
        .map(|value| count_wire(value, operation))
        .transpose()?;
    let descriptor_occurrence = path
        .descriptor_occurrence
        .map(|value| count_wire(value, operation))
        .transpose()?;
    Ok(PathInfo {
        service_primary: path.service_primary,
        included_services: path
            .included_services
            .as_ref()
            .map(|references| {
                references
                    .iter()
                    .map(|reference| {
                        Ok(IncludedServiceInfo {
                            uuid: reference.uuid.clone(),
                            occurrence: count_wire(reference.occurrence, operation)?,
                        })
                    })
                    .collect::<std::result::Result<Vec<_>, DispatchError>>()
            })
            .transpose()?,
        service_uuid: path.service_uuid.clone(),
        service_occurrence: count_wire(path.service_occurrence, operation)?,
        characteristic_uuid: path.characteristic_uuid.clone(),
        characteristic_occurrence,
        descriptor_uuid: path.descriptor_uuid.clone(),
        descriptor_occurrence,
        properties: u32::from(path.properties),
        access: path.access.as_ref().map(access_info),
        service_access: path.service_access.map(service_access_name),
    })
}

fn service_access_name(access: ServiceAccess) -> String {
    match access {
        ServiceAccess::Open => "open".to_owned(),
        ServiceAccess::OsReserved => "os-reserved".to_owned(),
        ServiceAccess::AccessDenied => "access-denied".to_owned(),
    }
}

/// Path selector input. UUIDs are canonicalized by
/// [`DesktopCentral::selector`]; occurrences select among duplicates.
#[napi(object)]
pub struct SelectorInput {
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: Option<u32>,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: Option<String>,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: Option<u32>,
    #[napi(js_name = "descriptorUuid")]
    pub descriptor_uuid: Option<String>,
    #[napi(js_name = "descriptorOccurrence")]
    pub descriptor_occurrence: Option<u32>,
}

fn selector_of(input: &SelectorInput) -> std::result::Result<PathSelector, DispatchError> {
    DesktopCentral::<DispatchRadio>::selector(
        &input.service_uuid,
        input.service_occurrence.map(u64::from),
        input.characteristic_uuid.as_deref(),
        input.characteristic_occurrence.map(u64::from),
        input.descriptor_uuid.as_deref(),
        input.descriptor_occurrence.map(u64::from),
    )
    .map_err(DispatchError::from)
}

/// `gatt.read` / `gatt.read-descriptor` arguments.
#[napi(object)]
pub struct ReadOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    pub selector: SelectorInput,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct AcquiredOptions {
    pub handle: String,
    pub lease: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}
#[napi(object)]
pub struct AcquiredWriteOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub handle: String,
    pub lease: String,
    pub value: Buffer,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}
#[napi(object)]
pub struct AcquiredInfo {
    pub handle: String,
    pub mtu: u32,
}

/// `gatt.write` arguments. `mode` is `with-response` (default) or
/// `without-response`.
#[napi(object)]
pub struct WriteOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    pub selector: SelectorInput,
    pub value: Buffer,
    pub mode: Option<String>,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// `gatt.write-descriptor` arguments (the core writes descriptors with a
/// response; it takes no write mode).
#[napi(object)]
pub struct WriteDescriptorOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    pub selector: SelectorInput,
    pub value: Buffer,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

fn write_mode(mode: Option<&str>) -> std::result::Result<&'static str, DispatchError> {
    match mode {
        None | Some("with-response") => Ok("with-response"),
        Some("without-response") => Ok("without-response"),
        Some(other) => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.write-mode",
            format!("unknown write mode {other:?}"),
        )),
    }
}

/// One exact characteristic claim in an ordered group.
#[napi(object)]
pub struct OrderedMemberInput {
    #[napi(js_name = "memberId")]
    pub member_id: String,
    pub selector: SelectorInput,
    #[napi(js_name = "deliveryMode")]
    pub delivery_mode: Option<String>,
    #[napi(js_name = "preferredDeliveryMode")]
    pub preferred_delivery_mode: Option<String>,
}

#[napi(object)]
pub struct OrderedOpenOptions {
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "metadataVersion")]
    pub metadata_version: Option<u32>,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    pub lease: String,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: String,
    #[napi(js_name = "databaseGeneration")]
    pub database_generation: String,
    pub members: Vec<OrderedMemberInput>,
    #[napi(js_name = "maxItems")]
    pub max_items: u32,
    #[napi(js_name = "maxBytes")]
    pub max_bytes: u32,
    #[napi(js_name = "maxControls")]
    pub max_controls: u32,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct OrderedRecordingMemberInput {
    #[napi(js_name = "memberId")]
    pub member_id: String,
    #[napi(js_name = "publicMemberId")]
    pub public_member_id: String,
    pub selector: SelectorInput,
    #[napi(js_name = "deliveryMode")]
    pub delivery_mode: Option<String>,
    #[napi(js_name = "preferredDeliveryMode")]
    pub preferred_delivery_mode: Option<String>,
}
#[napi(object)]
pub struct OrderedRecordingStartOptions {
    #[napi(js_name = "startHandle")]
    pub start_handle: String,
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "metadataVersion")]
    pub metadata_version: Option<u32>,
    #[napi(js_name = "recordingId")]
    pub recording_id: String,
    #[napi(js_name = "recordingMaxBytes")]
    pub recording_max_bytes: u32,
    #[napi(js_name = "recordingMaxRecords")]
    pub recording_max_records: u32,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: String,
    #[napi(js_name = "databaseGeneration")]
    pub database_generation: String,
    pub members: Vec<OrderedRecordingMemberInput>,
    #[napi(js_name = "maxItems")]
    pub max_items: u32,
    #[napi(js_name = "maxBytes")]
    pub max_bytes: u32,
    #[napi(js_name = "maxControls")]
    pub max_controls: u32,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct RetainConnectionLeaseOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "sourceLease")]
    pub source_lease: String,
    #[napi(js_name = "destinationLease")]
    pub destination_lease: String,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: String,
}

#[derive(Default)]
struct OrderedRecordingStartSlot {
    signature: Option<String>,
    retired: bool,
    worker_failed: bool,
    launch_pending: bool,
    result: Option<String>,
    owner: Option<Arc<ubm_desktop::ordered_recording::OrderedRecording<DispatchRadio>>>,
    recovery_capability: Option<String>,
}

#[napi(object)]
pub struct OrderedMarkerGroupOptions {
    #[napi(js_name = "reservationKey")]
    pub reservation_key: String,
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
}
#[napi(object)]
pub struct OrderedMarkerReservationOptions {
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
}
#[napi(object)]
pub struct OrderedMarkerStartOptions {
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    pub selector: SelectorInput,
    pub value: Buffer,
    #[napi(js_name = "withResponse")]
    pub with_response: bool,
}

#[napi(object)]
pub struct RecordingMarkerGroupOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "recordingId")]
    pub recording_id: String,
    pub lease: String,
    #[napi(js_name = "reservationKey")]
    pub reservation_key: String,
}

#[napi(object)]
pub struct RecordingReclaimOptions {
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "recordingId")]
    pub recording_id: String,
    pub capability: String,
    pub lease: String,
    #[napi(js_name = "callerKey")]
    pub caller_key: String,
    #[napi(js_name = "requestId")]
    pub request_id: Option<String>,
}

struct RecordingReclaimHostReceipt {
    id: u64,
    capability: String,
    forgotten: bool,
}
#[napi(object)]
pub struct RecordingMarkerOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "recordingId")]
    pub recording_id: String,
    pub lease: String,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
}
#[napi(object)]
pub struct RecordingMarkerStartOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "recordingId")]
    pub recording_id: String,
    pub lease: String,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    pub selector: SelectorInput,
    pub value: Buffer,
    #[napi(js_name = "withResponse")]
    pub with_response: bool,
}

#[napi(object)]
pub struct OrderedGroupOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

#[napi(object)]
pub struct OrderedCapacityGeneration {
    pub kind: String,
    pub value: String,
}

#[napi(object)]
pub struct OrderedCapacityOptions {
    #[napi(js_name = "wireVersion")]
    pub wire_version: u32,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    #[napi(js_name = "sourceGeneration")]
    pub source_generation: OrderedCapacityGeneration,
    #[napi(js_name = "maxBytes")]
    pub max_bytes: u32,
}

#[napi(object)]
pub struct OrderedCapacityResult {
    #[napi(js_name = "previousMaxBytes")]
    pub previous_max_bytes: u32,
    #[napi(js_name = "maxBytes")]
    pub max_bytes: u32,
    #[napi(js_name = "maximumMaxBytes")]
    pub maximum_max_bytes: u32,
}

#[napi(object)]
pub struct OrderedDeliveryOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "collectionId")]
    pub collection_id: String,
    #[napi(js_name = "deliveryId")]
    pub delivery_id: String,
}

#[napi(object)]
pub struct OrderedDeliveryInfo {
    #[napi(js_name = "deliveryId")]
    pub delivery_id: Option<String>,
    pub record: String,
}

#[napi(object)]
pub struct OrderedDiscardInfo {
    #[napi(js_name = "receiptId")]
    pub receipt_id: String,
    #[napi(js_name = "discardedDeliveryId")]
    pub discarded_delivery_id: String,
    pub evidence: String,
}

fn ordered_discard_info(
    receipt: ubm_desktop::central::OrderedDiscardReceipt,
) -> Result<OrderedDiscardInfo> {
    let encoded = ubm_desktop::ordered_wire::encode_discard_receipt_versioned(&receipt, 2)
        .ok_or_else(ordered_encoding_error)?;
    Ok(OrderedDiscardInfo {
        receipt_id: receipt.receipt_id.to_string(),
        discarded_delivery_id: receipt.discarded_delivery_id.to_string(),
        evidence: encoded["evidence"].to_string(),
    })
}

fn ordered_encoding_error() -> Error {
    to_napi(DispatchError::new(
        BleErrorCode::ProtocolIncompatible.as_str(),
        BleErrorDomain::Core.as_str(),
        "dispatch.ordered.encode",
        "ordered evidence is not representable within the negotiated revision and size limit",
    ))
}

fn ordered_u64(value: &str, operation: &'static str) -> std::result::Result<u64, DispatchError> {
    let parsed = value.parse::<u64>().map_err(|_| {
        DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Gatt.as_str(),
            operation,
            "expected canonical unsigned decimal",
        )
    })?;
    if parsed.to_string() != value {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Gatt.as_str(),
            operation,
            "expected canonical unsigned decimal",
        ));
    }
    Ok(parsed)
}

/// `gatt.subscribe` arguments. `deliveryMode` (`notification` /
/// `indication`) is a hard requirement carried to the radio, which writes
/// that CCCD mode or refuses before any effect; absent, the radio picks.
#[napi(object)]
pub struct SubscribeOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    pub selector: SelectorInput,
    pub consumer: String,
    #[napi(js_name = "deliveryMode")]
    pub delivery_mode: Option<String>,
    #[napi(js_name = "preferredDeliveryMode")]
    pub preferred_delivery_mode: Option<String>,
    /// The consumer's overflow policy (`error` by default): what the core
    /// does when values outrun the consumer or are lost upstream
    /// (finding 131).
    #[napi(js_name = "overflowPolicy")]
    pub overflow_policy: Option<String>,
    /// Opaque scope of the reservation the trusted host acquired before CCCD
    /// enablement.  The producer is inferred as `subscription`.
    #[napi(js_name = "terminalEvidenceScope")]
    pub terminal_evidence_scope: Option<TerminalEvidenceScopeInput>,
    #[napi(js_name = "terminalEvidenceScopeUtf16le")]
    pub terminal_evidence_scope_utf16le: Option<Buffer>,
    /// Private host operation identity used to stage the same canonical
    /// source-failure terminal bytes the provider later commits.
    #[napi(js_name = "terminalEvidenceOperation")]
    pub terminal_evidence_operation: Option<String>,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// One consumer's cumulative stream accounting in the core (finding 131).
#[napi(object)]
pub struct ConsumerCountersInfo {
    #[napi(js_name = "droppedItems")]
    pub dropped_items: i64,
    #[napi(js_name = "droppedBytes")]
    pub dropped_bytes: i64,
    #[napi(js_name = "replacedItems")]
    pub replaced_items: i64,
    /// Values lost before they reached the core (radio intake or forwarder).
    #[napi(js_name = "upstreamLost")]
    pub upstream_lost: i64,
    pub terminated: bool,
}

/// Live native resources, independent of JavaScript wrapper counts.
#[napi(object)]
pub struct ResourceCountersInfo {
    #[napi(js_name = "nativeGattAdmissions")]
    pub native_gatt_admissions: i64,
    #[napi(js_name = "acquiredGattTransports")]
    pub acquired_gatt_transports: i64,
    #[napi(js_name = "pendingGattAcquisitions")]
    pub pending_gatt_acquisitions: i64,
    #[napi(js_name = "routedSubscriptions")]
    pub routed_subscriptions: i64,
    #[napi(js_name = "pendingDisables")]
    pub pending_disables: i64,
    #[napi(js_name = "retainedEnablements")]
    pub retained_enablements: i64,
    #[napi(js_name = "liveOperations")]
    pub live_operations: i64,
    #[napi(js_name = "liveConnections")]
    pub live_connections: i64,
    #[napi(js_name = "liveConsumers")]
    pub live_consumers: i64,
    #[napi(js_name = "scanOwned")]
    pub scan_owned: bool,
}

/// What the radio reported for one enablement: `notification`,
/// `indication`, or `unknown` when the platform does not say.
#[napi(object)]
pub struct SubscribeInfo {
    pub delivery: String,
}

/// Subscription identity arguments (take/poll/unsubscribe). The budget and
/// ticket apply to `unsubscribe` only.
#[napi(object)]
pub struct SubscriptionOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub selector: SelectorInput,
    pub consumer: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// One typed notification poll outcome (F17): `value`, `empty` (live),
/// `terminal` (overflow, exactly once), `invalidated` (with `cause`
/// `services-changed` / `link-ended`), or `closed`.
#[napi(object)]
pub struct NotificationReceiptInfo {
    #[napi(js_name = "receivedAtUtcMs")]
    pub received_at_utc_ms: f64,
    #[napi(js_name = "receivedAtMonotonicMs")]
    pub received_at_monotonic_ms: f64,
    #[napi(js_name = "clockId")]
    pub clock_id: String,
    pub origin: String,
}

#[napi(object)]
pub struct NotificationPollInfo {
    pub kind: String,
    pub value: Option<Buffer>,
    pub receipt: Option<NotificationReceiptInfo>,
    pub provenance: Option<String>,
    #[napi(js_name = "sourceGeneration")]
    pub source_generation: Option<String>,
    #[napi(js_name = "sourceOrdinal")]
    pub source_ordinal: Option<String>,
    pub cause: Option<String>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    pub generation: Option<String>,
    #[napi(js_name = "skippedRecords")]
    pub skipped_records: Option<String>,
    #[napi(js_name = "droppedItems")]
    pub dropped_items: Option<i64>,
    #[napi(js_name = "droppedBytes")]
    pub dropped_bytes: Option<i64>,
    #[napi(js_name = "replacedItems")]
    pub replaced_items: Option<i64>,
    #[napi(js_name = "terminalEvidence")]
    pub terminal_evidence: Option<TerminalEvidencePendingInfo>,
}

/// Opaque capability for a bounded retained peer-source failure. This is
/// deliberately available only through the explicit V2 poll/read/ack route:
/// adding a new discriminator to the established notification poll would let
/// a 5.2.1 consumer mistake a recovery offer for an ordinary stream record.
#[napi(object)]
pub struct PeerSourceFailureRecoveryDescriptorInfo {
    pub protocol: u32,
    pub representation: String,
    pub host: String,
    pub peer: String,
    #[napi(js_name = "sourceGenerationIdentity")]
    pub source_generation_identity: String,
    #[napi(js_name = "nativeGroup")]
    pub native_group: String,
    pub transfer: String,
    pub recovery: String,
    #[napi(js_name = "encodedLength")]
    pub encoded_length: String,
    #[napi(js_name = "chunkBytes")]
    pub chunk_bytes: u32,
    /// Opaque source-time recipient authority, issued only by V2 polling.
    #[napi(js_name = "recipientLease")]
    pub recipient_lease: Option<String>,
}

/// Additive V2 notification poll. Its `recovery` member is populated only
/// when `kind` is `source-failure-recovery`.
#[napi(object)]
pub struct NotificationPollV2Info {
    pub kind: String,
    #[napi(js_name = "sourceFailure")]
    pub source_failure: Option<String>,
    pub value: Option<Buffer>,
    pub receipt: Option<NotificationReceiptInfo>,
    pub provenance: Option<String>,
    #[napi(js_name = "sourceGeneration")]
    pub source_generation: Option<String>,
    #[napi(js_name = "sourceOrdinal")]
    pub source_ordinal: Option<String>,
    pub cause: Option<String>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    pub generation: Option<String>,
    #[napi(js_name = "skippedRecords")]
    pub skipped_records: Option<String>,
    #[napi(js_name = "droppedItems")]
    pub dropped_items: Option<i64>,
    #[napi(js_name = "droppedBytes")]
    pub dropped_bytes: Option<i64>,
    #[napi(js_name = "replacedItems")]
    pub replaced_items: Option<i64>,
    pub recovery: Option<PeerSourceFailureRecoveryDescriptorInfo>,
    /// Exact producer failure carried with a V2 recovery offer. This is a
    /// diagnostic projection; V1 receives the same error as its rejection.
    #[napi(js_name = "recoveryError")]
    pub recovery_error: Option<String>,
    #[napi(js_name = "terminalEvidence")]
    pub terminal_evidence: Option<TerminalEvidencePendingInfo>,
}

#[napi(object)]
pub struct PeerSourceFailureRecoveryReadOptions {
    pub descriptor: PeerSourceFailureRecoveryDescriptorInfo,
    pub offset: String,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub selector: SelectorInput,
    pub consumer: String,
    #[napi(js_name = "recipientLease")]
    pub recipient_lease: String,
}

#[napi(object)]
pub struct PeerSourceFailureRecoveryAcknowledgeOptions {
    pub descriptor: PeerSourceFailureRecoveryDescriptorInfo,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub selector: SelectorInput,
    pub consumer: String,
    #[napi(js_name = "recipientLease")]
    pub recipient_lease: String,
}

#[napi(object)]
pub struct PeerSourceFailureRecoveryChunkInfo {
    pub offset: String,
    #[napi(js_name = "nextOffset")]
    pub next_offset: String,
    pub bytes: Buffer,
    pub done: bool,
}

/// A restored, exact recipient handle. The opaque lease is deliberately
/// preserved verbatim: enumeration does not mint a new subscription, epoch,
/// or authority after a desktop restart.
#[napi(object)]
pub struct DurablePeerSourceFailureRecoveryHandleInfo {
    pub descriptor: PeerSourceFailureRecoveryDescriptorInfo,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: String,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: String,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: String,
    pub consumer: String,
    #[napi(js_name = "recipientLease")]
    pub recipient_lease: String,
    #[napi(js_name = "contiguousRead")]
    pub contiguous_read: String,
    pub acknowledged: bool,
    #[napi(js_name = "producerAck")]
    pub producer_ack: String,
}

fn opaque_id_to_wire(id: [u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in id {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn opaque_id_from_wire(
    value: &str,
    operation: &'static str,
) -> std::result::Result<[u8; 16], DispatchError> {
    if value.len() != 32
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        || value != value.to_ascii_lowercase()
    {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Gatt.as_str(),
            operation,
            "expected lowercase 16-byte hexadecimal identity",
        ));
    }
    let mut bytes = [0_u8; 16];
    for (index, slot) in bytes.iter_mut().enumerate() {
        let start = index * 2;
        *slot = u8::from_str_radix(&value[start..start + 2], 16).map_err(|_| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Gatt.as_str(),
                operation,
                "expected lowercase 16-byte hexadecimal identity",
            )
        })?;
    }
    Ok(bytes)
}

fn peer_source_failure_descriptor_info(
    descriptor: ubm_core::oversized_evidence::PeerSourceFailureDescriptor,
) -> PeerSourceFailureRecoveryDescriptorInfo {
    PeerSourceFailureRecoveryDescriptorInfo {
        protocol: u32::from(descriptor.protocol),
        representation: descriptor.representation.to_owned(),
        host: opaque_id_to_wire(descriptor.identity.host),
        peer: opaque_id_to_wire(descriptor.identity.peer),
        source_generation_identity: opaque_id_to_wire(descriptor.identity.source_generation),
        native_group: opaque_id_to_wire(descriptor.identity.native_group),
        transfer: opaque_id_to_wire(descriptor.identity.transfer),
        recovery: opaque_id_to_wire(descriptor.identity.recovery),
        encoded_length: descriptor.encoded_length.to_string(),
        chunk_bytes: descriptor.chunk_bytes,
        recipient_lease: None,
    }
}

fn peer_source_failure_descriptor_from_info(
    descriptor: PeerSourceFailureRecoveryDescriptorInfo,
    operation: &'static str,
) -> std::result::Result<ubm_core::oversized_evidence::PeerSourceFailureDescriptor, DispatchError> {
    if descriptor.protocol != 1
        || descriptor.representation
            != ubm_core::oversized_evidence::PEER_SOURCE_FAILURE_REPRESENTATION
        || descriptor.chunk_bytes == 0
    {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Gatt.as_str(),
            operation,
            "unsupported peer source failure recovery descriptor",
        ));
    }
    let encoded_length = ordered_u64(&descriptor.encoded_length, operation)?;
    Ok(ubm_core::oversized_evidence::PeerSourceFailureDescriptor {
        protocol: 1,
        representation: ubm_core::oversized_evidence::PEER_SOURCE_FAILURE_REPRESENTATION,
        identity: ubm_core::oversized_evidence::PeerSourceFailureIdentity {
            host: opaque_id_from_wire(&descriptor.host, operation)?,
            peer: opaque_id_from_wire(&descriptor.peer, operation)?,
            source_generation: opaque_id_from_wire(
                &descriptor.source_generation_identity,
                operation,
            )?,
            native_group: opaque_id_from_wire(&descriptor.native_group, operation)?,
            transfer: opaque_id_from_wire(&descriptor.transfer, operation)?,
            recovery: opaque_id_from_wire(&descriptor.recovery, operation)?,
        },
        encoded_length,
        chunk_bytes: descriptor.chunk_bytes,
    })
}

/// Cancel outcome: the winning terminal, never a guess.
#[napi(object)]
pub struct CancelInfo {
    pub outcome: String,
    pub kind: Option<String>,
    pub cause: Option<String>,
    #[napi(js_name = "reachedRadio")]
    pub reached_radio: Option<bool>,
}

fn cancel_info(outcome: &CompletionOutcome) -> CancelInfo {
    match outcome {
        CompletionOutcome::Settled {
            kind,
            cause,
            reached_radio,
            ..
        } => CancelInfo {
            outcome: "settled".to_owned(),
            kind: Some(kind.as_str().to_owned()),
            cause: cause.map(|code| code.as_str().to_owned()),
            reached_radio: Some(*reached_radio),
        },
        CompletionOutcome::DuplicateSuppressed { .. } => CancelInfo {
            outcome: "duplicate-suppressed".to_owned(),
            kind: None,
            cause: None,
            reached_radio: None,
        },
        CompletionOutcome::ContenderIgnored => CancelInfo {
            outcome: "contender-ignored".to_owned(),
            kind: None,
            cause: None,
            reached_radio: None,
        },
    }
}

/// What a ticket cancel did: `recorded-before-admission` (the op ends
/// `operation.aborted` without a radio call), `forwarded` (exactly the one
/// core op the ticket names was cancelled; `cancel` is the core's answer),
/// or `already-settled`.
#[napi(object)]
pub struct TicketCancelInfo {
    pub outcome: String,
    #[napi(js_name = "operationId")]
    pub operation_id: Option<String>,
    pub cancel: Option<CancelInfo>,
}

/// One connection-lifecycle event (PR210-11) or a gap marker. `kind` is
/// `link-lost`, `released` (with `requested`), `services-changed`, or
/// `lagged` (the receiver fell more than `missed` events behind: every
/// stream it owns must be treated as overflowed) / `closed`.
#[napi(object)]
pub struct LifecycleEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    #[napi(js_name = "peerKey")]
    pub peer_key: Option<String>,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    pub requested: Option<bool>,
    pub missed: Option<i64>,
    /// Existing typed platform-detail JSON; wide native integers retain exact decimal strings.
    pub platform: Option<String>,
}

/// Private operation-owned release report, not a separately polled event.
#[napi(object)]
pub struct ConnectionReleaseInfo {
    pub schema: String,
    pub state: String,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    pub platform: Option<String>,
}

fn lifecycle_event_wire(
    event: ubm_desktop::LifecycleEvent,
) -> std::result::Result<LifecycleEventInfo, DispatchError> {
    let (kind, requested) = lifecycle_kind_wire(event.kind);
    Ok(LifecycleEventInfo {
        kind: kind.to_owned(),
        sequence: Some(number_wire(
            event.sequence,
            "dispatch.take-lifecycle-event",
        )?),
        peer_id: Some(event.peer_id),
        peer_key: Some(event.peer_key),
        connection_generation: event.connection_generation,
        requested,
        missed: None,
        platform: event.platform.as_ref().map(platform_wire),
    })
}

/// One native source callback that could not be associated with an accepted
/// graph. It is intentionally separate from connection lifecycle events.
#[napi(object)]
pub struct SourceUncertaintyEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    pub code: Option<String>,
    pub operation: Option<String>,
    pub detail: Option<String>,
    pub platform: Option<String>,
    pub missed: Option<i64>,
}

fn source_uncertainty_event_wire(
    event: SourceUncertaintyEvent,
) -> std::result::Result<SourceUncertaintyEventInfo, DispatchError> {
    Ok(SourceUncertaintyEventInfo {
        kind: "source-uncertain".to_owned(),
        sequence: Some(number_wire(
            event.sequence,
            "dispatch.take-source-uncertainty-event",
        )?),
        peer_id: Some(event.peer_id),
        code: Some(event.error.code().as_str().to_owned()),
        operation: Some(event.error.operation().to_owned()),
        detail: event.error.detail().map(str::to_owned),
        platform: event.error.platform().map(platform_wire),
        missed: None,
    })
}

/// One adapter power-state change the OS reported, or a gap marker
/// (`kind`: `state` / `lagged` / `closed`).
#[napi(object)]
pub struct AdapterEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    pub state: Option<String>,
    pub missed: Option<i64>,
}

/// One core attachment tuple (the core's own generation identities).
#[napi(object)]
pub struct AttachmentTupleInfo {
    #[napi(js_name = "attachmentId")]
    pub attachment_id: String,
    #[napi(js_name = "backendInstanceId")]
    pub backend_instance_id: String,
    #[napi(js_name = "backendGeneration")]
    pub backend_generation: String,
    #[napi(js_name = "adapterId")]
    pub adapter_id: String,
    #[napi(js_name = "adapterGeneration")]
    pub adapter_generation: String,
}

/// One adapter reset (finding 57) after the core's teardown, or a gap
/// marker (`lagged` / `closed`).
#[napi(object)]
pub struct AdapterResetEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    /// The core's power fact at this reset boundary, never a later status
    /// read from the consumer.
    pub power: Option<String>,
    /// The matching adapter-event sequence, when the reset followed one.
    #[napi(js_name = "adapterSequence")]
    pub adapter_sequence: Option<i64>,
    /// `powered-off` / `resetting` / `unsupported` / `unauthorized` /
    /// `removed` / `daemon-restarted`.
    pub cause: Option<String>,
    pub previous: Option<AttachmentTupleInfo>,
    pub current: Option<AttachmentTupleInfo>,
    #[napi(js_name = "cancelledOperations")]
    pub cancelled_operations: Option<i64>,
    #[napi(js_name = "endedScan")]
    pub ended_scan: Option<String>,
    #[napi(js_name = "releasedLinks")]
    pub released_links: Option<Vec<String>>,
    #[napi(js_name = "endedSubscriptions")]
    pub ended_subscriptions: Option<i64>,
    /// OS releases that did not complete, each in the error wire form.
    #[napi(js_name = "releaseFailures")]
    pub release_failures: Option<Vec<String>>,
    pub missed: Option<i64>,
}

/// The adapter facts the core admits against (finding 58); a fact never
/// reported is absent.
#[napi(object)]
pub struct AdapterStatusInfo {
    pub power: Option<String>,
    pub authorization: Option<String>,
    pub availability: String,
    pub lost: bool,
}

/// One resolved radio peer with the core's connection facts (LEGACY-AUDIT-2
/// N5): what a lagged lifecycle receiver re-reads instead of guessing.
/// An absent fact means the core holds no connection record for the peer.
#[napi(object)]
pub struct PeerRecordInfo {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "peerKey")]
    pub peer_key: String,
    #[napi(js_name = "connectionState")]
    pub connection_state: Option<String>,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    #[napi(js_name = "databaseGeneration")]
    pub database_generation: Option<String>,
    #[napi(js_name = "databaseState")]
    pub database_state: Option<String>,
}

/// A platform's structured answer staged on a synthetic fault (finding 113).
#[napi(object)]
pub struct StagePlatformDetail {
    pub domain: String,
    pub code: String,
    pub message: Option<String>,
    pub metadata: Option<HashMap<String, Either3<String, i64, bool>>>,
}

fn staged_platform(platform: StagePlatformDetail) -> PlatformDetail {
    let mut staged = PlatformDetail::new(platform.domain, platform.code);
    if let Some(message) = platform.message {
        staged = staged.with_message(message);
    }
    for (key, value) in platform.metadata.unwrap_or_default() {
        let value = match value {
            Either3::A(text) => PlatformValue::Text(text),
            Either3::B(number) => PlatformValue::Int(number),
            Either3::C(flag) => PlatformValue::Bool(flag),
        };
        staged = staged.with_metadata(key, value);
    }
    staged
}

/// Peer-scoped control arguments (security, address type).
#[napi(object)]
pub struct PeerControlOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// Link-security facts the OS reports (`bond`: bonded / not-bonded /
/// unknown; `pairingPossible` `null` when the OS does not say).
#[napi(object)]
pub struct SecurityStateInfo {
    pub bond: String,
    #[napi(js_name = "pairingPossible")]
    pub pairing_possible: Option<bool>,
}

fn security_info(state: &SecurityState) -> SecurityStateInfo {
    SecurityStateInfo {
        bond: state.bond.as_str().to_owned(),
        pairing_possible: state.pairing_possible,
    }
}

/// `security.pair` arguments. `secureConnections` `require` / `disallow`
/// directs the LE pairing generation (needs a host generation controller;
/// without one it is `capability.unsupported` before any effect); absent
/// defers to the platform.
#[napi(object)]
pub struct PairOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "secureConnections")]
    pub secure_connections: Option<String>,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// What one ceremony achieved: `paired` / `already-paired` (with `state`),
/// `rejected` (with `reason`), or `cancelled`.
#[napi(object)]
pub struct PairOutcomeInfo {
    pub outcome: String,
    pub state: Option<SecurityStateInfo>,
    pub reason: Option<String>,
}

/// What a cancel achieved, read from the ceremony's own answer.
#[napi(object)]
pub struct CancelPairingInfo {
    pub outcome: String,
    pub reason: Option<String>,
}

/// One link-security change, or a gap marker (`state` / `lagged` / `closed`).
#[napi(object)]
pub struct SecurityEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    pub state: Option<SecurityStateInfo>,
    pub missed: Option<i64>,
}

/// `peer.address-targeting` arguments (`addressType`: public / random).
#[napi(object)]
pub struct ResolveAddressOptions {
    pub address: String,
    #[napi(js_name = "addressType")]
    pub address_type: String,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// `gatt.maximum-write-length` arguments: the lease-held link, one
/// characteristic of the current database, and the write mode.
#[napi(object)]
pub struct ConnectionMaximumWriteLengthOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    #[napi(js_name = "withResponse")]
    pub with_response: bool,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// `maximumWriteLength` arguments.
#[napi(object)]
pub struct MaximumWriteLengthOptions {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub lease: String,
    pub selector: SelectorInput,
    #[napi(js_name = "withResponse")]
    pub with_response: bool,
    #[napi(js_name = "timeoutMs")]
    pub timeout_ms: Option<u32>,
    pub ticket: Option<String>,
}

/// One row of the core's capability registration for a desktop OS.
#[napi(object)]
pub struct CapabilityStateInfo {
    pub id: String,
    pub state: String,
    pub limitation: Option<String>,
}

fn parse_address_type(value: &str) -> std::result::Result<AddressType, DispatchError> {
    match value {
        "public" => Ok(AddressType::Public),
        "random" => Ok(AddressType::Random),
        other => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.address-type",
            format!("unknown address type {other:?} (public, random)"),
        )),
    }
}

fn parse_secure_connections(
    value: Option<&str>,
) -> std::result::Result<Option<SecureConnections>, DispatchError> {
    match value {
        None | Some("prefer") => Ok(None),
        Some("require") => Ok(Some(SecureConnections::Require)),
        Some("disallow") => Ok(Some(SecureConnections::Disallow)),
        Some(other) => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.secure-connections",
            format!("unknown secureConnections {other:?} (prefer, require, disallow)"),
        )),
    }
}

fn desktop_os(platform: &str) -> std::result::Result<DesktopOs, DispatchError> {
    match platform {
        "corebluetooth" => Ok(DesktopOs::MacOs),
        "winrt" => Ok(DesktopOs::Windows),
        "bluez" => Ok(DesktopOs::Linux),
        other => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.capability-states",
            format!("unknown platform {other:?} (bluez, corebluetooth, winrt)"),
        )),
    }
}

fn pair_outcome_info(outcome: PairOutcome) -> PairOutcomeInfo {
    match outcome {
        PairOutcome::Paired(state) => PairOutcomeInfo {
            outcome: "paired".to_owned(),
            state: Some(security_info(&state)),
            reason: None,
        },
        PairOutcome::AlreadyPaired(state) => PairOutcomeInfo {
            outcome: "already-paired".to_owned(),
            state: Some(security_info(&state)),
            reason: None,
        },
        PairOutcome::Rejected(reason) => PairOutcomeInfo {
            outcome: "rejected".to_owned(),
            state: None,
            reason,
        },
        PairOutcome::Cancelled => PairOutcomeInfo {
            outcome: "cancelled".to_owned(),
            state: None,
            reason: None,
        },
    }
}

#[napi(object)]
pub struct ConnectionPhyInfo {
    #[napi(js_name = "txPhy")]
    pub tx_phy: String,
    #[napi(js_name = "rxPhy")]
    pub rx_phy: String,
}

/// Observed connection parameters. Interval and supervision timeout are
/// microseconds.
#[napi(object)]
pub struct ConnectionParametersInfo {
    #[napi(js_name = "intervalUs")]
    pub interval_us: u32,
    pub latency: u32,
    #[napi(js_name = "supervisionTimeoutUs")]
    pub supervision_timeout_us: u32,
}

/// One connection-parameter report (`state`) or a gap marker.
#[napi(object)]
pub struct ConnectionParametersEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    #[napi(js_name = "intervalUs")]
    pub interval_us: Option<u32>,
    pub latency: Option<u32>,
    #[napi(js_name = "supervisionTimeoutUs")]
    pub supervision_timeout_us: Option<u32>,
    pub missed: Option<i64>,
    pub error: Option<String>,
}

/// One write-without-response readiness report (`state`) or a gap marker.
#[napi(object)]
pub struct WriteReadinessEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "peerId")]
    pub peer_id: Option<String>,
    #[napi(js_name = "connectionGeneration")]
    pub connection_generation: Option<String>,
    pub ready: Option<bool>,
    pub missed: Option<i64>,
}

/// A scan the OS ended without a stop request (`terminal`), or a gap marker.
#[napi(object)]
pub struct ScanTerminalEventInfo {
    pub kind: String,
    pub sequence: Option<i64>,
    #[napi(js_name = "operationId")]
    pub operation_id: Option<String>,
    pub aborted: Option<bool>,
    #[napi(js_name = "requestedStop")]
    pub requested_stop: Option<bool>,
    pub detail: Option<String>,
    /// A retained source terminal awaiting JavaScript's canonical commit.
    #[napi(js_name = "terminalEvidence")]
    pub terminal_evidence: Option<TerminalEvidencePendingInfo>,
    #[napi(js_name = "joinedTerminalEvidence")]
    pub joined_terminal_evidence: Option<Vec<JoinedScanTerminalEvidenceInfo>>,
    /// Private, authenticated source-stage failure wire. A normal dispatch
    /// failure still rejects; only an already-observed scan terminal may use
    /// this explicit discriminator.
    #[napi(js_name = "stageFailure")]
    pub stage_failure: Option<String>,
    pub missed: Option<i64>,
}

#[napi(object)]
pub struct JoinedScanTerminalEvidenceInfo {
    pub scope: TerminalEvidenceScopeInput,
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "pendingToken")]
    pub pending_token: String,
    #[napi(js_name = "stageFailure")]
    pub stage_failure: Option<String>,
}

#[napi(object)]
pub struct JoinedScanEvidenceOptions {
    #[napi(js_name = "operationId")]
    pub operation_id: String,
    pub scope: TerminalEvidenceScopeInput,
    #[napi(js_name = "scopeUtf16le")]
    pub scope_utf16le: Option<Buffer>,
    #[napi(js_name = "terminalOperation")]
    pub terminal_operation: Option<String>,
    #[napi(js_name = "sourceStopped")]
    pub source_stopped: Option<bool>,
    #[napi(js_name = "localTerminal")]
    pub local_terminal: Option<LocalScanTerminalInput>,
    #[napi(js_name = "ownerLease")]
    pub owner_lease: Option<bool>,
}

#[napi(object)]
pub struct LocalScanTerminalInput {
    pub reason: String,
    #[napi(js_name = "droppedItems")]
    pub dropped_items: String,
    #[napi(js_name = "droppedBytes")]
    pub dropped_bytes: String,
    #[napi(js_name = "replacedItems")]
    pub replaced_items: String,
}

#[derive(Clone)]
struct TerminalEvidenceBinding {
    scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope,
    reservation_id: String,
    recipient: Option<String>,
    terminal_operation: Option<String>,
}

#[derive(Default)]
struct JoinedScanEvidence {
    operation_id: Option<String>,
    ended: bool,
    bindings: HashMap<String, TerminalEvidenceBinding>,
    local_debts: HashMap<String, LocalScanDebt>,
    failures: HashMap<String, String>,
}

#[derive(Clone)]
struct LocalScanDebt {
    binding: TerminalEvidenceBinding,
    canonical: Vec<u8>,
}

#[napi(object)]
pub struct ScanEvidenceRetryInfo {
    pub failures: Vec<String>,
}

/// Synchronously retains an exact evidence-bound scan terminal before a
/// bounded broadcast receiver can report it as lagged. The desktop central
/// admits one scan, so this contains at most its still-unacknowledged terminal.
#[derive(Default)]
struct ScanTerminalRetention {
    ledger:
        Arc<StdMutex<Option<Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>>>>,
    bindings: Arc<StdMutex<HashMap<String, TerminalEvidenceBinding>>>,
    joined: Arc<StdMutex<JoinedScanEvidence>>,
    pending: Arc<StdMutex<VecDeque<ScanTerminalEvent>>>,
    retained: Arc<StdMutex<HashSet<(String, u64)>>>,
    failures: Arc<StdMutex<HashMap<(String, u64), DispatchError>>>,
}

impl ScanTerminalRetention {
    fn new(
        ledger: Option<Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>>,
    ) -> Self {
        Self {
            ledger: Arc::new(StdMutex::new(ledger)),
            bindings: Arc::new(StdMutex::new(HashMap::new())),
            joined: Arc::new(StdMutex::new(JoinedScanEvidence::default())),
            pending: Arc::new(StdMutex::new(VecDeque::new())),
            retained: Arc::new(StdMutex::new(HashSet::new())),
            failures: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn retain(&self, event: ScanTerminalEvent) {
        // Retention is the last pre-JavaScript durable handoff. The project
        // policy for internal poison is to recover the protected state, not
        // turn an already-admitted terminal into an invisible loss.
        let mut joined = self.joined.lock().unwrap_or_else(PoisonError::into_inner);
        if joined.operation_id.as_deref() == Some(event.operation_id.as_str()) {
            joined.ended = true;
        }
        let bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
        let binding = bindings.get(event.operation_id.as_str()).cloned();
        drop(bindings);
        let key = (event.operation_id.as_str().to_owned(), event.sequence);
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut joined_failures = Vec::new();
        if joined.operation_id.as_deref() == Some(event.operation_id.as_str()) {
            for (id, binding) in &joined.bindings {
                let stage = match (
                    ledger.as_ref(),
                    binding.recipient.as_deref(),
                    binding.terminal_operation.as_deref(),
                ) {
                    (Some(ledger), Some(recipient), Some(operation)) => ledger
                        .stage(
                            id,
                            recipient,
                            &canonical_scan_terminal_bytes(binding, &event, operation),
                        )
                        .map_err(|error| {
                            terminal_evidence_error(error, "dispatch.scan-terminal-stage")
                        }),
                    _ => Err(DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Stream.as_str(),
                        "dispatch.scan-terminal-stage",
                        "scan terminal evidence binding is incomplete",
                    )),
                };
                if let Err(error) = stage {
                    joined_failures.push((id.clone(), error.wire_message()));
                }
            }
        }
        joined.failures.extend(joined_failures);
        let has_joined = !joined.bindings.is_empty()
            && joined.operation_id.as_deref() == Some(event.operation_id.as_str());
        drop(joined);
        let Some(binding) = binding else {
            if has_joined {
                let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                let mut retained = self.retained.lock().unwrap_or_else(PoisonError::into_inner);
                if key.1 == 0 || retained.insert(key) {
                    pending.push_back(event);
                }
            }
            return;
        };
        let stage = match (
            ledger.as_ref(),
            binding.recipient.as_deref(),
            binding.terminal_operation.as_deref(),
        ) {
            (Some(ledger), Some(recipient), Some(operation)) => {
                let canonical = canonical_scan_terminal_bytes(&binding, &event, operation);
                ledger
                    .stage(&binding.reservation_id, recipient, &canonical)
                    .map_err(|error| terminal_evidence_error(error, "dispatch.scan-terminal-stage"))
            }
            _ => Err(DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                "dispatch.scan-terminal-stage",
                "scan terminal evidence was not bound to an authenticated recipient and operation",
            )),
        };
        if let Err(error) = stage {
            self.failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key.clone(), error);
        }
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let mut retained = self.retained.lock().unwrap_or_else(PoisonError::into_inner);
        if key.1 != 0 && !retained.insert(key) {
            return;
        }
        pending.push_back(event);
    }

    fn take_failure(&self, event: &ScanTerminalEvent) -> Option<DispatchError> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(event.operation_id.as_str().to_owned(), event.sequence))
            .cloned()
    }
}

/// The exact `terminal-evidence-codec.ts` stable JSON shape for a desktop
/// scan terminal.  Source publication happens before JavaScript can observe
/// the terminal, so the native half must produce the same bytes that the
/// public provider will later commit and hydrate.
fn canonical_scan_terminal_bytes(
    binding: &TerminalEvidenceBinding,
    event: &ScanTerminalEvent,
    operation: &str,
) -> Vec<u8> {
    let mut json = String::from("{\"formatVersion\":1,\"scope\":{");
    json.push_str("\"incarnation\":");
    json.push_str(&canonical_scope_json_string(
        binding,
        3,
        &binding.scope.incarnation,
    ));
    json.push_str(",\"managerId\":");
    json.push_str(&canonical_scope_json_string(
        binding,
        1,
        &binding.scope.manager_id,
    ));
    json.push_str(",\"operationId\":");
    json.push_str(&canonical_scope_json_string(
        binding,
        2,
        &binding.scope.operation_id,
    ));
    json.push_str("},\"terminal\":{\"droppedBytes\":0,\"droppedItems\":0");
    if event.aborted && event.sequence != 0 {
        json.push_str(
            ",\"error\":{\"code\":\"scan.start-failed\",\"domain\":\"scan\",\"operation\":",
        );
        json.push_str(&canonical_json_string(operation));
        json.push_str(",\"platform\":{\"code\":\"scan-terminated\",\"domain\":\"desktop-rust-core\",\"metadata\":{},\"safeMessage\":");
        json.push_str(&json_string_utf16_prefix(&event.detail, 512));
        json.push_str("},\"retryability\":\"never\"}");
    }
    json.push_str(",\"kind\":\"terminal\",\"reason\":");
    json.push_str(if event.sequence == 0 {
        "\"owner-released\""
    } else if event.aborted {
        "\"source-failed\""
    } else {
        "\"closed\""
    });
    json.push_str(",\"replacedItems\":0}}");
    json.into_bytes()
}

fn commit_joined_release(
    ledger: &ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger,
    debt: &LocalScanDebt,
) -> Result<TerminalEvidenceReceiptInfo> {
    const OP: &str = "dispatch.scan-detach-evidence";
    let binding = &debt.binding;
    let recipient = binding.recipient.as_deref().ok_or_else(|| {
        to_napi(DispatchError::new(
            BleErrorCode::LifecycleInvalidState.as_str(),
            BleErrorDomain::Stream.as_str(),
            OP,
            "missing recipient",
        ))
    })?;
    ledger
        .stage(&binding.reservation_id, recipient, &debt.canonical)
        .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?;
    let digest: [u8; 32] = Sha256::digest(&debt.canonical).into();
    let committed = ledger
        .commit(&binding.reservation_id, &debt.canonical, digest)
        .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?;
    Ok(TerminalEvidenceReceiptInfo {
        producer: binding.scope.producer.clone(),
        reference: committed.reference,
        byte_length: committed.byte_length.to_string(),
        digest: terminal_digest_hex(committed.digest),
        format_version: u32::from(committed.format_version),
        durability: "committed".to_owned(),
        scope: TerminalEvidenceScopeInput {
            manager_id: binding.scope.manager_id.clone(),
            operation_id: binding.scope.operation_id.clone(),
            incarnation: binding.scope.incarnation.clone(),
        },
        scope_utf16le: binding.scope.scope_utf16le.clone().map(Buffer::from),
    })
}

fn canonical_joined_local_terminal(
    binding: &TerminalEvidenceBinding,
    operation_id: &str,
    local: Option<&LocalScanTerminalInput>,
) -> Result<Vec<u8>> {
    const OP: &str = "dispatch.scan-detach-evidence";
    let operation = binding.terminal_operation.as_deref().ok_or_else(|| {
        to_napi(DispatchError::new(
            BleErrorCode::LifecycleInvalidState.as_str(),
            BleErrorDomain::Stream.as_str(),
            OP,
            "missing terminal operation",
        ))
    })?;
    let event = ScanTerminalEvent {
        sequence: 0,
        operation_id: OperationId::new(operation_id.to_owned())
            .map_err(|error| to_napi(error.into()))?,
        aborted: false,
        detail: String::new(),
    };
    let base = canonical_scan_terminal_bytes(binding, &event, operation);
    let Some(local) = local else {
        return Ok(base);
    };
    let parse = |value: &str| -> Result<u64> {
        let parsed = value
            .parse::<u64>()
            .ok()
            .filter(|number| number.to_string() == value && *number <= 9_007_199_254_740_991)
            .ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "invalid local terminal counters",
                ))
            })?;
        Ok(parsed)
    };
    if local.reason != "overflow" && local.reason != "owner-released" {
        return Err(to_napi(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            OP,
            "invalid local terminal reason",
        )));
    }
    let text = String::from_utf8(base).map_err(|_| {
        to_napi(DispatchError::new(
            BleErrorCode::PlatformFailure.as_str(),
            BleErrorDomain::Stream.as_str(),
            OP,
            "invalid canonical scope",
        ))
    })?;
    let prefix = text
        .split_once(",\"terminal\":")
        .map(|(prefix, _)| prefix)
        .ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::PlatformFailure.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "invalid canonical terminal",
            ))
        })?;
    Ok(format!("{prefix},\"terminal\":{{\"droppedBytes\":{},\"droppedItems\":{},\"kind\":\"terminal\",\"reason\":\"{}\",\"replacedItems\":{}}}}}", parse(&local.dropped_bytes)?, parse(&local.dropped_items)?, local.reason, parse(&local.replaced_items)?).into_bytes())
}

fn canonical_subscription_source_failure_bytes(
    binding: &TerminalEvidenceBinding,
    error: &DesktopError,
    public_operation: &str,
) -> std::result::Result<Vec<u8>, DispatchError> {
    let mut encoding_version_2 = false;
    let mut terminal_error = serde_json::Map::new();
    terminal_error.insert("code".to_owned(), serde_json::json!(error.code_str()));
    if let Some(commit) = error.commit().and_then(|commit| match commit.as_str() {
        "unknown" => Some("uncertain"),
        "not-dispatched" => Some("not-dispatched"),
        _ => None,
    }) {
        terminal_error.insert("commit".to_owned(), serde_json::json!(commit));
    }
    terminal_error.insert(
        "domain".to_owned(),
        serde_json::json!(error.domain().as_str()),
    );
    terminal_error.insert("operation".to_owned(), serde_json::json!(public_operation));
    if let Some(platform_detail) = error.platform() {
        let mut platform = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
            &platform_wire(platform_detail),
        )
        .map_err(|_| {
            DispatchError::new(
                BleErrorCode::PlatformFailure.as_str(),
                BleErrorDomain::Platform.as_str(),
                "dispatch.poll-notification",
                "subscription terminal evidence platform encoding failed",
            )
        })?;
        let message = platform
            .remove("message")
            .filter(|value| !value.is_null())
            .unwrap_or_else(|| serde_json::json!(error.detail().unwrap_or("")));
        platform.insert("safeMessage".to_owned(), message);
        if platform_detail.metadata.len() == 1 && platform_detail.metadata.contains_key("$bytes") {
            let metadata = platform
                .get_mut("metadata")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or_else(|| {
                    DispatchError::new(
                        BleErrorCode::PlatformFailure.as_str(),
                        BleErrorDomain::Platform.as_str(),
                        "dispatch.poll-notification",
                        "subscription terminal evidence metadata encoding failed",
                    )
                })?;
            let value = metadata.remove("$bytes").ok_or_else(|| {
                DispatchError::new(
                    BleErrorCode::PlatformFailure.as_str(),
                    BleErrorDomain::Platform.as_str(),
                    "dispatch.poll-notification",
                    "subscription terminal evidence bytes marker encoding failed",
                )
            })?;
            metadata.insert("$bytes".to_owned(), serde_json::Value::Array(vec![value]));
            encoding_version_2 = true;
        }
        terminal_error.insert("platform".to_owned(), serde_json::Value::Object(platform));
    } else {
        let mut metadata = serde_json::Map::new();
        if let Some(commit) = error.commit() {
            metadata.insert("commit".to_owned(), serde_json::json!(commit.as_str()));
        }
        if error.operation() != public_operation {
            metadata.insert(
                "coreOperation".to_owned(),
                serde_json::json!(error.operation()),
            );
        }
        if !error.detail().unwrap_or("").is_empty() || !metadata.is_empty() {
            terminal_error.insert(
                "platform".to_owned(),
                serde_json::json!({
                    "code": "core-detail",
                    "domain": "desktop-rust-core",
                    "metadata": metadata,
                    "safeMessage": error.detail().unwrap_or(""),
                }),
            );
        }
    }
    terminal_error.insert(
        "retryability".to_owned(),
        serde_json::json!(error.retryability().as_str()),
    );
    let terminal = serde_json::json!({
        "droppedBytes": 0,
        "droppedItems": 0,
        "error": serde_json::Value::Object(terminal_error),
        "kind": "terminal",
        "reason": "source-failed",
        "replacedItems": 0,
    });
    let scope = format!(
        "{{\"incarnation\":{},\"managerId\":{},\"operationId\":{}}}",
        canonical_scope_json_string(binding, 3, &binding.scope.incarnation),
        canonical_scope_json_string(binding, 1, &binding.scope.manager_id),
        canonical_scope_json_string(binding, 2, &binding.scope.operation_id),
    );
    let encoding_version = if encoding_version_2 {
        "\"encodingVersion\":2,"
    } else {
        ""
    };
    Ok(format!(
        "{{{encoding_version}\"formatVersion\":1,\"scope\":{scope},\"terminal\":{terminal}}}"
    )
    .into_bytes())
}

fn canonical_scope_json_string(
    binding: &TerminalEvidenceBinding,
    index: usize,
    fallback: &str,
) -> String {
    ubm_desktop::terminal_evidence_ledger::canonical_scope_json_string(
        binding.scope.scope_utf16le.as_deref(),
        index,
        fallback,
    )
}

/// Validate the private N-API UTF-16 sidecar before it becomes a durable
/// identity. N-API has already exposed the replacement-character projection
/// as strings; checking that projection prevents a trusted host from binding
/// one visible scope to unrelated raw bytes. A scalar-only sidecar is refused
/// so established scalar rows keep their original IDs.
fn validate_terminal_evidence_scope_utf16le(
    bytes: &[u8],
    producer: &str,
    scope: &TerminalEvidenceScopeInput,
    operation: &'static str,
) -> std::result::Result<Vec<u8>, DispatchError> {
    if bytes.len() < 16 {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence UTF-16 scope is truncated",
        ));
    }
    let mut offset = 16_usize;
    let mut fields = Vec::with_capacity(4);
    let mut contains_unpaired = false;
    let (length_fields, remainder) = bytes[..16].as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence UTF-16 scope header is malformed",
        ));
    }
    for length_bytes in length_fields {
        let length = u32::from_le_bytes(*length_bytes);
        let length = usize::try_from(length).map_err(|_| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "terminal evidence UTF-16 scope length exceeds this platform",
            )
        })?;
        if length == 0 {
            return Err(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "terminal evidence UTF-16 scope field is empty",
            ));
        }
        let byte_length = length.checked_mul(2).ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "terminal evidence UTF-16 scope length overflows",
            )
        })?;
        let end = offset
            .checked_add(byte_length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| {
                DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    operation,
                    "terminal evidence UTF-16 scope payload is truncated",
                )
            })?;
        let (unit_pairs, remainder) = bytes[offset..end].as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "terminal evidence UTF-16 scope payload is malformed",
            ));
        }
        let units: Vec<u16> = unit_pairs
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        for (index, unit) in units.iter().copied().enumerate() {
            if (0xd800..=0xdbff).contains(&unit) {
                if !matches!(units.get(index + 1), Some(next) if (0xdc00..=0xdfff).contains(next)) {
                    contains_unpaired = true;
                }
            } else if (0xdc00..=0xdfff).contains(&unit)
                && !matches!(units.get(index.wrapping_sub(1)), Some(previous) if (0xd800..=0xdbff).contains(previous))
            {
                contains_unpaired = true;
            }
        }
        fields.push(String::from_utf16_lossy(&units));
        offset = end;
    }
    if offset != bytes.len() || !contains_unpaired {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence UTF-16 scope must exactly encode an exceptional JavaScript scope",
        ));
    }
    let expected = [
        producer,
        &scope.manager_id,
        &scope.operation_id,
        &scope.incarnation,
    ];
    if fields.iter().map(String::as_str).ne(expected) {
        return Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Stream.as_str(),
            operation,
            "terminal evidence UTF-16 scope disagrees with its visible scope",
        ));
    }
    Ok(bytes.to_vec())
}

fn canonical_json_string(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

/// JavaScript's `String.prototype.slice(0, 512)` counts UTF-16 code units,
/// including a possible final unpaired high surrogate. `serde_json` can only
/// serialize valid Rust UTF-8, so write that one boundary form explicitly.
fn json_string_utf16_prefix(value: &str, maximum_units: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(maximum_units).collect();
    ubm_desktop::terminal_evidence_ledger::canonical_json_string_utf16_units(&units)
}

#[derive(Clone)]
struct PendingSubscriptionTerminal {
    binding: TerminalEvidenceBinding,
    reason: String,
    dropped_items: i64,
    dropped_bytes: i64,
    replaced_items: i64,
    source_failure: Option<String>,
    source_error: Option<DesktopError>,
}

#[napi(object)]
pub struct TerminalEvidencePendingInfo {
    #[napi(js_name = "reservationId")]
    pub reservation_id: String,
    #[napi(js_name = "pendingToken")]
    pub pending_token: String,
}

#[napi(object)]
pub struct TerminalEvidenceAcknowledgeOptions {
    #[napi(js_name = "pendingToken")]
    pub pending_token: String,
}

/// Rust-side execution witness: how many calls of each verb this central
/// admitted into `DesktopCentral` (the "Rust ingress" count acceptance
/// reads — TypeScript never schedules these).
#[napi(object)]
pub struct DispatchCountersInfo {
    #[napi(js_name = "scanStart")]
    pub scan_start: i64,
    #[napi(js_name = "scanStop")]
    pub scan_stop: i64,
    pub connect: i64,
    pub disconnect: i64,
    pub discover: i64,
    pub read: i64,
    pub write: i64,
    #[napi(js_name = "readDescriptor")]
    pub read_descriptor: i64,
    #[napi(js_name = "writeDescriptor")]
    pub write_descriptor: i64,
    pub subscribe: i64,
    pub unsubscribe: i64,
    #[napi(js_name = "notificationValues")]
    pub notification_values: i64,
    #[napi(js_name = "readRssi")]
    pub read_rssi: i64,
    #[napi(js_name = "readEffectiveMtu")]
    pub read_effective_mtu: i64,
    #[napi(js_name = "adapterState")]
    pub adapter_state: i64,
    pub cancel: i64,
    pub security: i64,
    #[napi(js_name = "resolveAddress")]
    pub resolve_address: i64,
    #[napi(js_name = "maximumWriteLength")]
    pub maximum_write_length: i64,
}

#[derive(Default)]
struct DispatchCounters {
    scan_start: AtomicU64,
    scan_stop: AtomicU64,
    connect: AtomicU64,
    disconnect: AtomicU64,
    discover: AtomicU64,
    read: AtomicU64,
    write: AtomicU64,
    read_descriptor: AtomicU64,
    write_descriptor: AtomicU64,
    subscribe: AtomicU64,
    unsubscribe: AtomicU64,
    notification_values: AtomicU64,
    read_rssi: AtomicU64,
    read_effective_mtu: AtomicU64,
    adapter_state: AtomicU64,
    cancel: AtomicU64,
    security: AtomicU64,
    resolve_address: AtomicU64,
    maximum_write_length: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

impl DispatchCounters {
    fn wire(&self) -> std::result::Result<DispatchCountersInfo, DispatchError> {
        const OP: &str = "dispatch.counters";
        let read = |counter: &AtomicU64| number_wire(counter.load(Ordering::Relaxed), OP);
        Ok(DispatchCountersInfo {
            scan_start: read(&self.scan_start)?,
            scan_stop: read(&self.scan_stop)?,
            connect: read(&self.connect)?,
            disconnect: read(&self.disconnect)?,
            discover: read(&self.discover)?,
            read: read(&self.read)?,
            write: read(&self.write)?,
            read_descriptor: read(&self.read_descriptor)?,
            write_descriptor: read(&self.write_descriptor)?,
            subscribe: read(&self.subscribe)?,
            unsubscribe: read(&self.unsubscribe)?,
            notification_values: read(&self.notification_values)?,
            read_rssi: read(&self.read_rssi)?,
            read_effective_mtu: read(&self.read_effective_mtu)?,
            adapter_state: read(&self.adapter_state)?,
            cancel: read(&self.cancel)?,
            security: read(&self.security)?,
            resolve_address: read(&self.resolve_address)?,
            maximum_write_length: read(&self.maximum_write_length)?,
        })
    }
}

/// One release failure from shutdown, with its error in the wire form.
#[napi(object)]
pub struct CloseFailureInfo {
    #[napi(js_name = "resourceKind")]
    pub resource_kind: String,
    pub error: String,
}

/// Authoritative shutdown outcome (`released` / `release-failed`).
#[napi(object)]
pub struct CloseReportInfo {
    pub state: String,
    pub failures: Vec<CloseFailureInfo>,
}

fn close_report_info(report: &ubm_desktop::ShutdownReport) -> CloseReportInfo {
    let mut failures = Vec::new();
    match &report.record {
        Err(error) => {
            failures.push(CloseFailureInfo {
                resource_kind: "central".to_owned(),
                error: DispatchError::from(error.clone()).wire_message(),
            });
        }
        Ok(record) => {
            for failure in record.failures() {
                failures.push(CloseFailureInfo {
                    resource_kind: failure.resource_kind().to_owned(),
                    error: DispatchError::new(
                        failure.code().as_str(),
                        BleErrorDomain::Cleanup.as_str(),
                        "dispatch.close",
                        "",
                    )
                    .wire_message(),
                });
            }
        }
    };
    for failure in &report.radio_close_failures {
        failures.push(CloseFailureInfo {
            resource_kind: "subscription".to_owned(),
            error: DispatchError::new(
                BleErrorCode::PlatformFailure.as_str(),
                BleErrorDomain::Cleanup.as_str(),
                "dispatch.close.radio-scope",
                format!("{:?}: {}", failure.scope, failure.detail),
            )
            .wire_message(),
        });
    }
    for error in &report.half_open_close_failures {
        failures.push(CloseFailureInfo {
            resource_kind: "connection".to_owned(),
            error: DispatchError::from(error.clone()).wire_message(),
        });
    }
    for error in &report.transport_close_failures {
        failures.push(CloseFailureInfo {
            resource_kind: "backend".to_owned(),
            error: DispatchError::from(error.clone()).wire_message(),
        });
    }
    if let Some(error) = &report.scan_stop_failure {
        failures.push(CloseFailureInfo {
            resource_kind: "scan".to_owned(),
            error: DispatchError::from(error.clone()).wire_message(),
        });
    }
    let state = if report.is_released() {
        "released"
    } else {
        "release-failed"
    };
    CloseReportInfo {
        state: state.to_owned(),
        failures,
    }
}

/// Synthetic advertisement staging (every fact optional but the peer).
#[napi(object)]
pub struct StageAdvertisementInput {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    pub address: Option<String>,
    #[napi(js_name = "addressType")]
    pub address_type: Option<Either<String, Null>>,
    pub rssi: Option<i32>,
    #[napi(js_name = "localName")]
    pub local_name: Option<String>,
    #[napi(js_name = "serviceUuids")]
    pub service_uuids: Option<Vec<String>>,
    #[napi(js_name = "manufacturerData")]
    pub manufacturer_data: Option<Vec<ManufacturerDataInfo>>,
    #[napi(js_name = "serviceData")]
    pub service_data: Option<Vec<ServiceDataInfo>>,
    #[napi(js_name = "txPower")]
    pub tx_power: Option<i32>,
    #[napi(js_name = "solicitedServiceUuids")]
    pub solicited_service_uuids: Option<Vec<String>>,
    #[napi(js_name = "overflowServiceUuids")]
    pub overflow_service_uuids: Option<Vec<String>>,
    pub connectable: Option<bool>,
    /// `advertisement` (default) or `device-state`.
    pub source: Option<String>,
}

fn staged_snapshot(
    input: &StageAdvertisementInput,
) -> std::result::Result<PeerSnapshot, DispatchError> {
    const OP: &str = "dispatch.stage-advertisement";
    let rssi = input
        .rssi
        .map(|value| {
            i16::try_from(value).map_err(|_| {
                DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    OP,
                    "rssi out of range",
                )
            })
        })
        .transpose()?;
    let tx_power = input
        .tx_power
        .map(|value| {
            i16::try_from(value).map_err(|_| {
                DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    OP,
                    "tx-power out of range",
                )
            })
        })
        .transpose()?;
    let mut manufacturer_data = Vec::new();
    for section in input.manufacturer_data.as_deref().unwrap_or(&[]) {
        let company_id = u16::try_from(section.company_id).map_err(|_| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                OP,
                "company-id out of range",
            )
        })?;
        manufacturer_data.push(ManufacturerData {
            company_id,
            payload: section.payload.as_ref().to_vec(),
        });
    }
    let service_data = input
        .service_data
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|section| ServiceData {
            uuid: section.uuid.clone(),
            payload: section.payload.as_ref().to_vec(),
        })
        .collect();
    Ok(PeerSnapshot {
        id: input.peer_id.clone(),
        address: input.address.clone(),
        service_uuids: input.service_uuids.clone().unwrap_or_default(),
        rssi,
        local_name: input.local_name.clone(),
        manufacturer_data,
        service_data,
        tx_power_level: tx_power,
        extras: AdvertisementExtras {
            capture_timestamp_ms: None,
            cached_name: None,
            address_type: input
                .address_type
                .as_ref()
                .and_then(|value| match value {
                    Either::A(value) => Some(value.as_str()),
                    Either::B(_) => None,
                })
                .map(parse_address_type)
                .transpose()?,
            solicited_service_uuids: input.solicited_service_uuids.clone(),
            overflow_service_uuids: input.overflow_service_uuids.clone(),
            connectable: input.connectable,
            appearance: None,
            raw_record: None,
            source: observation_source(input.source.as_deref())?,
        },
    })
}

fn observation_source(
    source: Option<&str>,
) -> std::result::Result<ObservationSource, DispatchError> {
    match source {
        None | Some("advertisement") => Ok(ObservationSource::Advertisement),
        Some("device-state") => Ok(ObservationSource::DeviceState),
        Some(other) => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.stage-advertisement",
            format!("unknown observation source {other:?}"),
        )),
    }
}

/// Synthetic staged descriptor.
#[napi(object)]
pub struct StageDescriptor {
    pub uuid: String,
    pub occurrence: u32,
}

/// Synthetic staged property flags.
#[napi(object)]
pub struct StageProperties {
    pub read: bool,
    pub write: bool,
    #[napi(js_name = "writeWithoutResponse")]
    pub write_without_response: bool,
    pub notify: bool,
    pub indicate: bool,
}

/// Synthetic staged characteristic.
#[napi(object)]
pub struct StageCharacteristic {
    pub uuid: String,
    pub occurrence: u32,
    pub properties: StageProperties,
    pub descriptors: Vec<StageDescriptor>,
}

/// Synthetic staged service.
#[napi(object)]
pub struct StageService {
    pub primary: Option<Either<bool, Null>>,
    pub included_services: Option<Either<Vec<IncludedServiceInfo>, Null>>,
    pub uuid: String,
    pub occurrence: u32,
    pub characteristics: Vec<StageCharacteristic>,
}

fn staged_services(services: &[StageService]) -> Vec<ServiceSnapshot> {
    services
        .iter()
        .map(|service| ServiceSnapshot {
            primary: service.primary.as_ref().and_then(|primary| match primary {
                Either::A(value) => Some(*value),
                Either::B(_) => None,
            }),
            included_services: service.included_services.as_ref().and_then(|references| {
                let Either::A(references) = references else {
                    return None;
                };
                Some(
                    references
                        .iter()
                        .map(
                            |reference| ubm_desktop::boundary::IncludedServiceReference {
                                uuid: reference.uuid.clone(),
                                occurrence: u64::from(reference.occurrence),
                            },
                        )
                        .collect(),
                )
            }),
            uuid: service.uuid.clone(),
            occurrence: u64::from(service.occurrence),
            characteristics: service
                .characteristics
                .iter()
                .map(|characteristic| ubm_desktop::CharacteristicSnapshot {
                    uuid: characteristic.uuid.clone(),
                    occurrence: u64::from(characteristic.occurrence),
                    properties: PropertyFlags {
                        read: characteristic.properties.read,
                        write: characteristic.properties.write,
                        write_without_response: characteristic.properties.write_without_response,
                        notify: characteristic.properties.notify,
                        indicate: characteristic.properties.indicate,
                    },
                    descriptors: characteristic
                        .descriptors
                        .iter()
                        .map(|descriptor| ubm_desktop::DescriptorSnapshot {
                            uuid: descriptor.uuid.clone(),
                            occurrence: u64::from(descriptor.occurrence),
                        })
                        .collect(),
                })
                .collect(),
            access: std::default::Default::default(),
        })
        .collect()
}

/// Synthetic notification staging. An omitted `epoch` stages a live value
/// under the peer's current routing epoch, so it delivers to the live
/// subscription even after reconnects; pass an explicit epoch only to stage
/// stale routing (F10: a mismatched epoch still drops).
#[napi(object)]
pub struct StageNotificationInput {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: Option<u32>,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: String,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: Option<u32>,
    pub epoch: Option<u32>,
    pub value: Buffer,
    #[napi(js_name = "sourceFailure")]
    pub source_failure: Option<StagePlatformDetail>,
}

/// One characteristic instance of a synthetic peer. An omitted `epoch` stages
/// live loss under the peer's current routing epoch; pass an explicit epoch
/// only to stage stale loss (F10).
#[napi(object)]
pub struct StageNotificationTarget {
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: Option<u32>,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: String,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: Option<u32>,
    pub epoch: Option<u32>,
}

/// One GATT access the synthetic radio received, addressed to its exact
/// instance (synthetic only): `kind` is `write-with-response`,
/// `write-without-response`, `descriptor-read` or `descriptor-write`.
#[napi(object)]
pub struct StagedGattAccess {
    pub kind: String,
    #[napi(js_name = "peerId")]
    pub peer_id: String,
    #[napi(js_name = "serviceUuid")]
    pub service_uuid: String,
    #[napi(js_name = "serviceOccurrence")]
    pub service_occurrence: u32,
    #[napi(js_name = "characteristicUuid")]
    pub characteristic_uuid: String,
    #[napi(js_name = "characteristicOccurrence")]
    pub characteristic_occurrence: u32,
    #[napi(js_name = "descriptorUuid")]
    pub descriptor_uuid: Option<String>,
    #[napi(js_name = "descriptorOccurrence")]
    pub descriptor_occurrence: Option<u32>,
}

fn staged_occurrence(value: u64) -> std::result::Result<u32, DispatchError> {
    u32::try_from(value).map_err(|_| {
        DispatchError::new(
            BleErrorCode::ProtocolViolation.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.staged-gatt-accesses",
            "occurrence out of range",
        )
    })
}

fn staged_gatt_access(
    kind: &str,
    key: InstanceKey,
    descriptor: Option<(String, u64)>,
) -> std::result::Result<StagedGattAccess, DispatchError> {
    let (peer_id, service_uuid, service_occurrence, characteristic_uuid, characteristic_occurrence) =
        key;
    let (descriptor_uuid, descriptor_occurrence) = match descriptor {
        Some((uuid, occurrence)) => (Some(uuid), Some(staged_occurrence(occurrence)?)),
        None => (None, None),
    };
    Ok(StagedGattAccess {
        kind: kind.to_owned(),
        peer_id,
        service_uuid,
        service_occurrence: staged_occurrence(service_occurrence)?,
        characteristic_uuid,
        characteristic_occurrence: staged_occurrence(characteristic_occurrence)?,
        descriptor_uuid,
        descriptor_occurrence,
    })
}

/// Every GATT access the synthetic radio received, grouped by kind and in
/// call order within each group: characteristic writes, then descriptor
/// reads, then descriptor writes.
fn staged_gatt_accesses(
    radio: &FakeRadio,
) -> std::result::Result<Vec<StagedGattAccess>, DispatchError> {
    let writes = radio.writes().into_iter().map(|(key, with_response)| {
        let kind = if with_response {
            "write-with-response"
        } else {
            "write-without-response"
        };
        staged_gatt_access(kind, key, None)
    });
    let descriptor_reads = radio
        .descriptor_reads()
        .into_iter()
        .map(|(key, uuid, occurrence)| {
            staged_gatt_access("descriptor-read", key, Some((uuid, occurrence)))
        });
    let descriptor_writes = radio
        .descriptor_writes()
        .into_iter()
        .map(|(key, uuid, occurrence)| {
            staged_gatt_access("descriptor-write", key, Some((uuid, occurrence)))
        });
    writes
        .chain(descriptor_reads)
        .chain(descriptor_writes)
        .collect()
}

fn parse_bond(value: &str) -> std::result::Result<ubm_desktop::BondState, DispatchError> {
    match value {
        "bonded" => Ok(ubm_desktop::BondState::Bonded),
        "not-bonded" => Ok(ubm_desktop::BondState::NotBonded),
        "unknown" => Ok(ubm_desktop::BondState::Unknown),
        other => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.bond",
            format!("unknown bond {other:?}"),
        )),
    }
}

/// Parse a radio-op name for synthetic flow control.
fn fault_op(name: &str) -> std::result::Result<FaultOp, DispatchError> {
    match name {
        "start-scan" => Ok(FaultOp::StartScan),
        "stop-scan" => Ok(FaultOp::StopScan),
        "connect" => Ok(FaultOp::Connect),
        "disconnect" => Ok(FaultOp::Disconnect),
        "discover" => Ok(FaultOp::Discover),
        "read" => Ok(FaultOp::Read),
        "write" => Ok(FaultOp::Write),
        "write-readiness" => Ok(FaultOp::WriteReadiness),
        "subscribe" => Ok(FaultOp::Subscribe),
        "unsubscribe" => Ok(FaultOp::Unsubscribe),
        "ordered-open" => Ok(FaultOp::OrderedOpen),
        "ordered-marker-before-admission" => Ok(FaultOp::OrderedMarkerBeforeAdmission),
        "ordered-marker-start" => Ok(FaultOp::OrderedMarkerStart),
        "ordered-marker-cancel" => Ok(FaultOp::OrderedMarkerCancel),
        "mtu" => Ok(FaultOp::Mtu),
        "adapter-name" => Ok(FaultOp::AdapterName),
        "rssi" => Ok(FaultOp::Rssi),
        "adapter-state" => Ok(FaultOp::AdapterState),
        "security-state" => Ok(FaultOp::SecurityState),
        "pair" => Ok(FaultOp::Pair),
        "cancel-pairing" => Ok(FaultOp::CancelPairing),
        "unpair" => Ok(FaultOp::Unpair),
        _ => Err(DispatchError::new(
            BleErrorCode::ArgumentInvalid.as_str(),
            BleErrorDomain::Core.as_str(),
            "dispatch.radio-op",
            format!("unknown radio op {name:?}"),
        )),
    }
}

/// One dispatch central: a [`DesktopCentral`] whose ops execute in Rust.
/// Open with [`UbmCentral::open`] (production radio) or
/// [`UbmCentral::open_synthetic`] (deterministic synthetic radio); release
/// with [`UbmCentral::close`], which is idempotent.
///
/// Cancellation: JS mints a ticket with [`UbmCentral::create_ticket`]
/// (synchronous, so it exists before the operation is even called), passes
/// its id in the operation's options, cancels it with
/// [`UbmCentral::cancel_ticket`] and releases it with
/// [`UbmCentral::release_ticket`] once the operation settled. A cancel that
/// arrives before core admission is recorded and the op ends
/// `operation.aborted` without a radio call; after admission it cancels
/// exactly that one core operation.
struct TicketRegistration {
    ticket: OpTicket,
    received: tokio::time::Instant,
    admission: Option<ubm_desktop::GattAdmission>,
}

/// Drain obsolete value history to a bounded live boundary, retaining exact
/// peer/generation faults. Keep the receiver itself so source closure survives.
fn retain_parameter_failures_at_fence(
    receiver: &mut broadcast::Receiver<ConnectionParametersEvent>,
) -> std::result::Result<VecDeque<ConnectionParametersEvent>, DesktopError> {
    let mut failures = VecDeque::new();
    for _ in 0..=4096 {
        match receiver.try_recv() {
            Ok(event) if event.error.is_some() => failures.push_back(event),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return Ok(failures),
        }
    }
    Err(DesktopError::new(
        BleErrorCode::StreamQuota,
        BleErrorDomain::Stream,
        "dispatch.parameter-reconciliation-fence",
    )
    .with_detail("parameter history could not establish a bounded source fence"))
}

#[napi]
pub struct UbmCentral {
    central: DesktopCentral<DispatchRadio>,
    /// Host-owned durable terminal evidence. It is intentionally separate
    /// from the radio and central: source activation reserves through this
    /// owner before it admits any terminal-bearing stream.
    terminal_evidence:
        Arc<StdMutex<Option<Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>>>>,
    /// Source bindings are established only after the preactivation attach
    /// succeeds. They remain until their terminal is durably committed.
    scan_terminal_evidence: Arc<StdMutex<HashMap<String, TerminalEvidenceBinding>>>,
    joined_scan_evidence: Arc<StdMutex<JoinedScanEvidence>>,
    pending_scan_terminals: Arc<StdMutex<VecDeque<ScanTerminalEvent>>>,
    retained_scan_terminal_sequences: Arc<StdMutex<HashSet<(String, u64)>>>,
    scan_terminal_failures: Arc<StdMutex<HashMap<(String, u64), DispatchError>>>,
    subscription_terminal_evidence: StdMutex<HashMap<String, TerminalEvidenceBinding>>,
    pending_subscription_terminals: StdMutex<HashMap<String, PendingSubscriptionTerminal>>,
    continuation: ubm_desktop::continuation_adapter::DesktopContinuation,
    lifecycle: AsyncMutex<broadcast::Receiver<LifecycleEvent>>,
    source_uncertainty: AsyncMutex<broadcast::Receiver<SourceUncertaintyEvent>>,
    adapter: AsyncMutex<broadcast::Receiver<AdapterEvent>>,
    security: AsyncMutex<broadcast::Receiver<SecurityEvent>>,
    write_readiness: AsyncMutex<broadcast::Receiver<WriteReadinessEvent>>,
    connection_parameters: AsyncMutex<broadcast::Receiver<ConnectionParametersEvent>>,
    retained_parameter_failures: AsyncMutex<VecDeque<ConnectionParametersEvent>>,
    scan_terminals: AsyncMutex<broadcast::Receiver<ScanTerminalEvent>>,
    adapter_resets: AsyncMutex<broadcast::Receiver<AdapterResetEvent>>,
    tickets: StdMutex<HashMap<String, TicketRegistration>>,
    next_ticket: AtomicU64,
    ordered_recording_starts: StdMutex<HashMap<u64, Arc<AsyncMutex<OrderedRecordingStartSlot>>>>,
    recording_reclaim_sessions: Arc<StdMutex<std::collections::HashSet<(String, String)>>>,
    recording_reclaim_requests:
        StdMutex<HashMap<(String, String, String), RecordingReclaimHostReceipt>>,
    next_ordered_recording_start: AtomicU64,
    recording_start_gate: AsyncMutex<()>,
    process_closing: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    ordered_recording_start_panic: AtomicU64,
    counters: DispatchCounters,
    generation: StdMutex<Option<Arc<dyn PairingGenerationController>>>,
    waker: Arc<EventWaker>,
}

async fn recorder_marker_authority(
    central: &UbmCentral,
    id: &str,
    peer: &str,
    lease: &str,
) -> Result<Arc<ubm_desktop::marker_reservation::MarkerReservationOwner<DispatchRadio>>> {
    if !central
        .recording_reclaim_sessions
        .lock()
        .map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Cleanup.as_str(),
                "dispatch.recording-marker.session",
                "recording session registry interrupted",
            ))
        })?
        .contains(&(id.to_owned(), lease.to_owned()))
    {
        return Err(to_napi(DispatchError::new(
            BleErrorCode::OwnershipDenied.as_str(),
            BleErrorDomain::Gatt.as_str(),
            "dispatch.recording-marker.session",
            "recording session is not authorized",
        )));
    }
    let registry = central.continuation.engine.recording_registry();
    let owner = registry
        .ordered_owner(id, &central.central)
        .map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::PlatformFailure.as_str(),
                BleErrorDomain::Platform.as_str(),
                "dispatch.recording-marker.owner",
                "recording owner lookup failed",
            ))
        })?
        .ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::OwnershipDenied.as_str(),
                BleErrorDomain::Gatt.as_str(),
                "dispatch.recording-marker.owner",
                "recording owner unavailable",
            ))
        })?;
    if owner.peer_id() != peer {
        return Err(to_napi(DispatchError::new(
            BleErrorCode::OwnershipDenied.as_str(),
            BleErrorDomain::Gatt.as_str(),
            "dispatch.recording-marker.owner",
            "recording peer does not match",
        )));
    }
    owner
        .marker_reservation_owner()
        .await
        .map_err(|error| match error {
            ubm_desktop::ordered_recording::RecordingError::Source(source) => fail(source),
            _ => to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.recording-marker.owner",
                "recording owner unavailable",
            )),
        })
}

async fn recorder_reclaim_authority(
    central: &UbmCentral,
    options: &RecordingReclaimOptions,
) -> Result<Arc<ubm_desktop::reclaim_reservation::ReclaimReservationOwner<DispatchRadio>>> {
    let registry = central.continuation.engine.recording_registry();
    let owner = registry
        .ordered_owner(&options.recording_id, &central.central)
        .map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::PlatformFailure.as_str(),
                BleErrorDomain::Platform.as_str(),
                "dispatch.recording-reclaim.owner",
                "recording owner lookup failed",
            ))
        })?
        .ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::OwnershipDenied.as_str(),
                BleErrorDomain::Gatt.as_str(),
                "dispatch.recording-reclaim.owner",
                "recording owner unavailable",
            ))
        })?;
    owner
        .reclaim_reservation_owner(&options.capability)
        .await
        .map_err(|error| match error {
            ubm_desktop::ordered_recording::RecordingError::Source(source) => fail(source),
            _ => to_napi(DispatchError::new(
                BleErrorCode::OwnershipDenied.as_str(),
                BleErrorDomain::Gatt.as_str(),
                "dispatch.recording-reclaim.owner",
                "recording capability denied",
            )),
        })
}

fn reclaim_status_wire(
    status: ubm_desktop::reclaim_reservation::ReclaimReservationStatus,
) -> String {
    use ubm_desktop::reclaim_reservation::ReclaimReservationStatus as S;
    match status {
        S::Reserved => serde_json::json!({"state":"reserved","error":null,"mappingCommitted":false}),
        S::Pending => serde_json::json!({"state":"pending","error":null,"mappingCommitted":false}),
        S::Ready => serde_json::json!({"state":"ready","error":null,"mappingCommitted":false}),
        S::Committed => serde_json::json!({"state":"committed","error":null,"mappingCommitted":true}),
        S::Releasing { mapping_committed } => serde_json::json!({"state":"releasing","error":null,"mappingCommitted":mapping_committed}),
        S::Released { mapping_committed } => serde_json::json!({"state":"released","error":null,"mappingCommitted":mapping_committed}),
        S::Retired { mapping_committed } => serde_json::json!({"state":"retired","error":null,"mappingCommitted":mapping_committed}),
        S::ReleaseFailed { mapping_committed, error } => serde_json::json!({"state":"release-failed","error":DispatchError::from(error).wire_message(),"mappingCommitted":mapping_committed}),
        S::Failed(error) => serde_json::json!({"state":"failed","error":DispatchError::from(error).wire_message(),"mappingCommitted":false}),
    }.to_string()
}

/// Wakes the host when the central has new work (an advertisement, a
/// notification value, a lifecycle, adapter, reset, security,
/// write-readiness or scan-end report), so the host's
/// pumps poll at once instead of on their next interval: the legacy
/// backends delivered by callback (LEGACY-AUDIT-4 R2). Wakes coalesce: one
/// call is in flight until the host thread runs it. The JS function never
/// keeps the process alive.
#[derive(Default)]
struct EventWaker {
    pending: Arc<AtomicBool>,
    function: StdMutex<Option<Box<dyn WakeTarget>>>,
    /// Wakes that could not be queued to the host (its pumps' interval
    /// still delivers the work; this counts the lost immediacy).
    failures: AtomicU64,
}

/// The host's wake callback, type-erased so only the napi entry point
/// instantiates the thread-safe function (and its N-API release).
trait WakeTarget: Send + Sync {
    fn wake_host(&self) -> Status;
}

impl WakeTarget for ThreadsafeFunction<(), ErrorStrategy::Fatal> {
    fn wake_host(&self) -> Status {
        self.call((), ThreadsafeFunctionCallMode::NonBlocking)
    }
}

impl EventWaker {
    fn wake(&self) {
        if self.pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(function) = self.function.lock() else {
            self.pending.store(false, Ordering::SeqCst);
            self.failures.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let queued = function
            .as_ref()
            .map_or(Status::Ok, |function| function.wake_host());
        if function.is_none() || queued != Status::Ok {
            self.pending.store(false, Ordering::SeqCst);
        }
        if queued != Status::Ok {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn observer_with_scan_terminal_retention(
        waker: &Arc<Self>,
        retention: &ScanTerminalRetention,
    ) -> ubm_desktop::central::CentralObserver {
        let waker = Arc::clone(waker);
        let retention = ScanTerminalRetention {
            ledger: Arc::clone(&retention.ledger),
            bindings: Arc::clone(&retention.bindings),
            joined: Arc::clone(&retention.joined),
            pending: Arc::clone(&retention.pending),
            retained: Arc::clone(&retention.retained),
            failures: Arc::clone(&retention.failures),
        };
        Arc::new(move |signal| {
            if let CentralSignal::ScanTerminal(event) = signal {
                retention.retain(event);
            }
            waker.wake();
        })
    }
}

impl UbmCentral {
    fn terminal_evidence(
        &self,
    ) -> Option<Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>> {
        self.terminal_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn subscription_terminal_key(
        peer_id: &str,
        selector: &SelectorInput,
        consumer: &str,
    ) -> String {
        format!(
            "{}\u{0}{:?}\u{0}{:?}\u{0}{:?}\u{0}{:?}\u{0}{}",
            peer_id,
            selector.service_uuid,
            selector.service_occurrence,
            selector.characteristic_uuid,
            selector.characteristic_occurrence,
            consumer
        )
    }

    fn retain_subscription_source_failure(
        &self,
        key: &str,
        error: &DesktopError,
        operation: &'static str,
    ) -> std::result::Result<Option<TerminalEvidencePendingInfo>, DispatchError> {
        let binding = self
            .subscription_terminal_evidence
            .lock()
            .map_err(|_| {
                DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    operation,
                    "subscription binding lock failed",
                )
            })?
            .get(key)
            .cloned();
        let Some(binding) = binding else {
            return Ok(None);
        };
        let recipient = binding.recipient.as_deref().ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "subscription source failure has no authenticated evidence recipient",
            )
        })?;
        let ledger = self.terminal_evidence().ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "subscription evidence binding outlived its ledger",
            )
        })?;
        let source_failure = DispatchError::from(error.clone()).wire_message();
        let canonical = canonical_subscription_source_failure_bytes(
            &binding,
            error,
            binding.terminal_operation.as_deref().ok_or_else(|| {
                DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    operation,
                    "subscription source failure has no terminal operation",
                )
            })?,
        )?;
        ledger
            .stage(&binding.reservation_id, recipient, &canonical)
            .map_err(|failure| terminal_evidence_error(failure, operation))?;
        self.pending_subscription_terminals
            .lock()
            .map_err(|_| {
                DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    operation,
                    "subscription terminal lock failed",
                )
            })?
            .entry(key.to_owned())
            .or_insert(PendingSubscriptionTerminal {
                binding: binding.clone(),
                reason: "source-failed".to_owned(),
                dropped_items: 0,
                dropped_bytes: 0,
                replaced_items: 0,
                source_failure: Some(source_failure),
                source_error: Some(error.clone()),
            });
        Ok(Some(TerminalEvidencePendingInfo {
            reservation_id: binding.reservation_id.clone(),
            pending_token: format!("subscription:{}", binding.reservation_id),
        }))
    }
    #[expect(
        dead_code,
        reason = "the retained reconciliation path preserves an already-staged scan terminal if a host delivery route is re-enabled"
    )]
    fn commit_scan_terminal_evidence(
        &self,
        event: &ScanTerminalEvent,
    ) -> std::result::Result<Option<TerminalEvidenceReceiptInfo>, DispatchError> {
        let binding = self
            .scan_terminal_evidence
            .lock()
            .map_err(|_| {
                DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    "dispatch.take-scan-terminal-event",
                    "terminal evidence binding lock failed",
                )
            })?
            .get(event.operation_id.as_str())
            .cloned();
        let Some(binding) = binding else {
            return Ok(None);
        };
        let ledger = self.terminal_evidence().ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                "dispatch.take-scan-terminal-event",
                "terminal evidence binding outlived its ledger",
            )
        })?;
        let canonical = serde_json::to_vec(&serde_json::json!({
            "formatVersion": 1,
            "scope": { "managerId": binding.scope.manager_id, "operationId": binding.scope.operation_id, "incarnation": binding.scope.incarnation },
            "terminal": { "kind": "terminal", "reason": if event.aborted { "source-failed" } else { "closed" }, "droppedItems": 0, "droppedBytes": 0, "replacedItems": 0 },
        })).map_err(|_| DispatchError::new(BleErrorCode::PlatformFailure.as_str(), BleErrorDomain::Platform.as_str(), "dispatch.take-scan-terminal-event", "terminal evidence encoding failed"))?;
        let digest: [u8; 32] = Sha256::digest(&canonical).into();
        let committed = ledger
            .commit(&binding.reservation_id, &canonical, digest)
            .map_err(|error| terminal_evidence_error(error, "dispatch.take-scan-terminal-event"))?;
        self.scan_terminal_evidence
            .lock()
            .map_err(|_| {
                DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    "dispatch.take-scan-terminal-event",
                    "terminal evidence binding lock failed",
                )
            })?
            .remove(event.operation_id.as_str());
        Ok(Some(TerminalEvidenceReceiptInfo {
            producer: binding.scope.producer,
            reference: committed.reference,
            byte_length: committed.byte_length.to_string(),
            digest: terminal_digest_hex(committed.digest),
            format_version: u32::from(committed.format_version),
            durability: "committed".to_owned(),
            scope: TerminalEvidenceScopeInput {
                manager_id: binding.scope.manager_id,
                operation_id: binding.scope.operation_id,
                incarnation: binding.scope.incarnation,
            },
            scope_utf16le: binding.scope.scope_utf16le.map(Buffer::from),
        }))
    }
    /// Fence source activation to the exact reservation that the trusted host
    /// created before it called the source entrypoint.  In particular this is
    /// deliberately an `attach`, never `reserve`: accepting a scope here must
    /// not allocate a second slot or let a caller choose an arbitrary id.
    fn terminal_evidence_scope_from_input(
        producer: &str,
        scope: &TerminalEvidenceScopeInput,
        scope_utf16le: Option<&Buffer>,
        operation: &'static str,
    ) -> std::result::Result<
        ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope,
        DispatchError,
    > {
        let raw = scope_utf16le
            .map(|bytes| {
                validate_terminal_evidence_scope_utf16le(bytes.as_ref(), producer, scope, operation)
            })
            .transpose()?;
        Ok(
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: producer.to_owned(),
                manager_id: scope.manager_id.clone(),
                operation_id: scope.operation_id.clone(),
                incarnation: scope.incarnation.clone(),
                scope_utf16le: raw,
            },
        )
    }

    fn attach_terminal_evidence_scope(
        &self,
        producer: &str,
        scope: Option<&TerminalEvidenceScopeInput>,
        scope_utf16le: Option<&Buffer>,
        operation: &'static str,
    ) -> std::result::Result<Option<TerminalEvidenceBinding>, DispatchError> {
        let Some(scope) = scope else {
            return Ok(None);
        };
        let ledger = self.terminal_evidence().ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                operation,
                "trusted terminal evidence storage was not configured",
            )
        })?;
        let exact_scope =
            Self::terminal_evidence_scope_from_input(producer, scope, scope_utf16le, operation)?;
        ledger
            .attach(&exact_scope)
            .map(|reservation| {
                Some(TerminalEvidenceBinding {
                    reservation_id: reservation.reservation_id,
                    scope: exact_scope,
                    recipient: None,
                    terminal_operation: None,
                })
            })
            .map_err(|error| terminal_evidence_error(error, operation))
    }

    fn configure_terminal_evidence(
        &self,
        binding: Option<TerminalEvidenceBinding>,
        operation: Option<&str>,
        dispatch_operation: &'static str,
    ) -> std::result::Result<Option<TerminalEvidenceBinding>, DispatchError> {
        let Some(mut binding) = binding else {
            return Ok(None);
        };
        let operation = operation.filter(|value| !value.is_empty()).ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                dispatch_operation,
                "terminal evidence requires a trusted terminal operation",
            )
        })?;
        let ledger = self.terminal_evidence().ok_or_else(|| {
            DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                dispatch_operation,
                "scan terminal evidence binding outlived its ledger",
            )
        })?;
        let recipient = ledger
            .bound_recipient(&binding.reservation_id)
            .map_err(|error| terminal_evidence_error(error, dispatch_operation))?;
        binding.recipient = Some(recipient.recipient);
        binding.terminal_operation = Some(operation.to_owned());
        Ok(Some(binding))
    }

    fn from_central(
        central: DesktopCentral<DispatchRadio>,
        waker: Arc<EventWaker>,
        retention: ScanTerminalRetention,
        _terminal_evidence: Option<
            Arc<ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger>,
        >,
    ) -> Self {
        // Receivers subscribe before the central is handed to JS: no
        // lifecycle or adapter event can be published unobserved between
        // open and the first take.
        let lifecycle = AsyncMutex::new(central.lifecycle_events());
        let source_uncertainty = AsyncMutex::new(central.source_uncertainty_events());
        let adapter = AsyncMutex::new(central.adapter_events());
        let security = AsyncMutex::new(central.security_events());
        let write_readiness = AsyncMutex::new(central.write_readiness_events());
        let connection_parameters = AsyncMutex::new(central.connection_parameter_events());
        let scan_terminals = AsyncMutex::new(central.scan_terminal_events());
        let adapter_resets = AsyncMutex::new(central.adapter_reset_events());
        Self {
            terminal_evidence: Arc::clone(&retention.ledger),
            scan_terminal_evidence: retention.bindings,
            joined_scan_evidence: retention.joined,
            pending_scan_terminals: retention.pending,
            retained_scan_terminal_sequences: retention.retained,
            scan_terminal_failures: retention.failures,
            subscription_terminal_evidence: StdMutex::new(HashMap::new()),
            pending_subscription_terminals: StdMutex::new(HashMap::new()),
            continuation: ubm_desktop::continuation_adapter::DesktopContinuation::new(
                central.clone(),
                desktop_runtime(),
            ),
            central,
            lifecycle,
            source_uncertainty,
            adapter,
            security,
            write_readiness,
            connection_parameters,
            retained_parameter_failures: AsyncMutex::new(VecDeque::new()),
            scan_terminals,
            adapter_resets,
            tickets: StdMutex::new(HashMap::new()),
            next_ticket: AtomicU64::new(1),
            ordered_recording_starts: StdMutex::new(HashMap::new()),
            recording_reclaim_sessions: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            recording_reclaim_requests: StdMutex::new(HashMap::new()),
            next_ordered_recording_start: AtomicU64::new(1),
            recording_start_gate: AsyncMutex::new(()),
            process_closing: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            ordered_recording_start_panic: AtomicU64::new(0),
            counters: DispatchCounters::default(),
            generation: StdMutex::new(None),
            waker,
        }
    }

    fn tickets(
        &self,
        operation: &'static str,
    ) -> std::result::Result<
        std::sync::MutexGuard<'_, HashMap<String, TicketRegistration>>,
        DispatchError,
    > {
        self.tickets.lock().map_err(|_| {
            DispatchError::new(
                BleErrorCode::LifecycleInvariantViolation.as_str(),
                BleErrorDomain::Core.as_str(),
                operation,
                "ticket registry lock poisoned",
            )
        })
    }

    /// Budget plus ticket for one call. An unknown ticket id is loud
    /// (`argument.invalid`): an op never silently runs uncancellable.
    fn control(
        &self,
        timeout_ms: Option<u32>,
        ticket: Option<&str>,
        operation: &'static str,
    ) -> std::result::Result<OpControl, DispatchError> {
        match ticket {
            None => Ok(OpControl::new(budget_of(timeout_ms), OpTicket::new())),
            Some(id) => {
                let mut tickets = self.tickets(operation)?;
                let registration = tickets.get_mut(id).ok_or_else(|| {
                    DispatchError::new(
                        BleErrorCode::ArgumentInvalid.as_str(),
                        BleErrorDomain::Core.as_str(),
                        operation,
                        format!("unknown ticket {id:?}"),
                    )
                })?;
                let budget = timeout_ms.map_or_else(Budget::unbounded, |ms| {
                    Budget::from_ms_at(registration.received, u64::from(ms))
                });
                let ctl = OpControl::new(budget, registration.ticket.clone());
                Ok(match registration.admission.take() {
                    Some(admission) => ctl.with_gatt_admission(admission),
                    None => ctl,
                })
            }
        }
    }

    fn prepare_write(
        &self,
        options: WriteOptions,
        wait_ready: bool,
    ) -> Result<impl std::future::Future<Output = Result<()>> + Send + 'static> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let mode = write_mode(options.mode.as_deref()).map_err(to_napi)?;
        if wait_ready && mode != "without-response" {
            return Err(fail(DesktopError::new(
                BleErrorCode::ArgumentInvalid,
                BleErrorDomain::Gatt,
                "dispatch.write-when-ready.mode",
            )));
        }
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.write",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        let ctl = self
            .central
            .bind_gatt_admission(&options.peer_id, ctl)
            .map_err(fail)?;
        let value = options.value.as_ref().to_vec();
        let peer = options.peer_id;
        let central = self.central.clone();
        bump(&self.counters.write);
        Ok(async move {
            if wait_ready {
                central
                    .write_when_ready(&peer, &selector, value, ctl)
                    .await
                    .map_err(fail)
            } else {
                central
                    .write(&peer, &selector, value, mode, ctl)
                    .await
                    .map_err(fail)
            }
        })
    }

    #[cfg(test)]
    async fn write(&self, options: WriteOptions) -> Result<()> {
        self.prepare_write(options, false)?.await
    }
}

fn fail(error: DesktopError) -> Error {
    to_napi(DispatchError::from(error))
}

#[napi]
impl UbmCentral {
    /// Open on the production radio for `platform` (checked against the
    /// radio this binary drives before anything opens) on the adapter
    /// `adapterId` names (`None` = the default adapter; any other adapter
    /// fails `adapter.unavailable`, never opening silently elsewhere).
    /// Without usable hardware this rejects with `adapter.unavailable`,
    /// never a synthetic fallback.
    #[napi(factory, catch_unwind)]
    pub async fn open(options: OpenOptions) -> Result<Self> {
        if options.owner.is_empty() {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.open",
                "owner must not be empty",
            )));
        }
        check_platform(&options.platform).map_err(to_napi)?;
        let connection_policy =
            parse_connection_policy(options.connection_policy, &options.platform)
                .map_err(to_napi)?;
        let bus = parse_bluez_bus(options.bluez_bus.as_deref()).map_err(to_napi)?;
        let terminal_evidence = open_terminal_evidence_ledger(
            options.terminal_evidence_directory.as_deref(),
            options.terminal_evidence_max_bytes.as_deref(),
            "dispatch.terminal-evidence-store",
        )
        .map_err(to_napi)?;
        let failure_evidence_store = match (
            options.failure_evidence_directory.as_deref(),
            options.failure_evidence_max_bytes.as_deref(),
        ) {
            (None, None) => None,
            (Some(directory), Some(max_bytes)) if !directory.is_empty() => {
                let max_bytes = max_bytes.parse::<u64>().map_err(|_| {
                    to_napi(DispatchError::new(
                        BleErrorCode::ArgumentInvalid.as_str(),
                        BleErrorDomain::Restoration.as_str(),
                        "dispatch.failure-evidence-store",
                        "failureEvidenceMaxBytes must be a positive integer",
                    ))
                })?;
                let max_bytes = usize::try_from(max_bytes).map_err(|_| {
                    to_napi(DispatchError::new(
                        BleErrorCode::ArgumentInvalid.as_str(),
                        BleErrorDomain::Restoration.as_str(),
                        "dispatch.failure-evidence-store",
                        "failureEvidenceMaxBytes exceeds this host's supported size",
                    ))
                })?;
                if max_bytes == 0 {
                    return Err(to_napi(DispatchError::new(
                        BleErrorCode::ArgumentInvalid.as_str(),
                        BleErrorDomain::Restoration.as_str(),
                        "dispatch.failure-evidence-store",
                        "failureEvidenceMaxBytes must be positive",
                    )));
                }
                Some(Arc::new(
                    btleplug::ubm_peer_notification_ingress::FileFailureEvidenceStore::open(
                        directory, max_bytes,
                    )
                    .map_err(|error| {
                        to_napi(DispatchError::new(
                            BleErrorCode::PlatformFailure.as_str(),
                            BleErrorDomain::Restoration.as_str(),
                            "dispatch.failure-evidence-store",
                            error.to_string(),
                        ))
                    })?,
                )
                    as Arc<
                        dyn btleplug::ubm_peer_notification_ingress::FailureEvidenceStore,
                    >)
            }
            _ => {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Restoration.as_str(),
                    "dispatch.failure-evidence-store",
                    "failure evidence directory and byte limit must be supplied together",
                )));
            }
        };
        let mut profile = CentralProfile::desktop(&options.owner);
        let waker = Arc::new(EventWaker::default());
        let scan_terminal_retention = ScanTerminalRetention::new(terminal_evidence.clone());
        profile.observer = Some(EventWaker::observer_with_scan_terminal_retention(
            &waker,
            &scan_terminal_retention,
        ));
        profile.adapter_id = options.adapter_id;
        profile.bluez_bus = bus;
        if options.pairing_generation.unwrap_or(false) {
            profile.register_capabilities =
                ubm_desktop::register_desktop_capabilities_with_pairing_generation;
        }
        // The radio and the central must never ride the host-owned ambient
        // runtime: napi tears its executor down during environment cleanup
        // (before finalizers run), stranding radio drops, forwarders and the
        // central's event loop on a dead handle. Both open on the shared
        // desktop executor, which outlives every central.
        let central = open_on_desktop_runtime(async move {
            let radio = BtleplugRadio::open_on_with_policy_and_failure_evidence_store(
                desktop_runtime(),
                profile.adapter_id.clone(),
                profile.bluez_bus,
                connection_policy,
                failure_evidence_store,
            )
            .await?;
            DesktopCentral::open_with(DispatchRadio::Radio(Box::new(radio)), profile).await
        })
        .await?;
        Ok(Self::from_central(
            central,
            waker,
            scan_terminal_retention,
            terminal_evidence,
        ))
    }

    /// Open on the deterministic synthetic radio (hardware-free CI leg).
    /// Staging methods feed it; every op still executes the production
    /// `DesktopCentral` path (admission, core transitions, deadlines).
    #[napi(factory, catch_unwind)]
    pub async fn open_synthetic(owner: String, options: Option<SyntheticOptions>) -> Result<Self> {
        if owner.is_empty() {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.open-synthetic",
                "owner must not be empty",
            )));
        }
        let mut profile = CentralProfile::desktop(&owner);
        let waker = Arc::new(EventWaker::default());
        profile.identity = Arc::new(ubm_desktop::DesktopIdentity::new("synthetic", &owner));
        let (
            platform,
            pairing_generation,
            terminal_evidence_directory,
            terminal_evidence_max_bytes,
        ) = options.map_or((None, false, None, None), |options| {
            (
                options.platform,
                options.pairing_generation.unwrap_or(false),
                options.terminal_evidence_directory,
                options.terminal_evidence_max_bytes,
            )
        });
        let terminal_evidence = open_terminal_evidence_ledger(
            terminal_evidence_directory.as_deref(),
            terminal_evidence_max_bytes.as_deref(),
            "dispatch.open-synthetic.terminal-evidence-store",
        )
        .map_err(to_napi)?;
        let scan_terminal_retention = ScanTerminalRetention::new(terminal_evidence.clone());
        profile.observer = Some(EventWaker::observer_with_scan_terminal_retention(
            &waker,
            &scan_terminal_retention,
        ));
        profile.register_capabilities =
            synthetic_registration(platform.as_deref(), pairing_generation).map_err(to_napi)?;
        // The synthetic radio models the named platform's legacy admission
        // and adapter-loss teardown, as the production radio does its OS's.
        let os = match platform.as_deref() {
            Some(name) => Some(desktop_os(name).map_err(to_napi)?),
            None => DesktopOs::current(),
        };
        let radio = FakeRadio::new();
        radio.set_os_policy(
            os.map_or(AdmissionPolicy::LifecycleOnly, platform_admission),
            true,
        );
        let central = open_on_desktop_runtime(async move {
            DesktopCentral::open_with(DispatchRadio::Synthetic(Box::new(radio)), profile).await
        })
        .await?;
        Ok(Self::from_central(
            central,
            waker,
            scan_terminal_retention,
            terminal_evidence,
        ))
    }

    /// Reserve host-owned durable capacity before shared core activates a
    /// scan or subscription source. The opaque reservation id is derived
    /// only from the producer and exact scope; callers never choose paths.
    #[napi(catch_unwind)]
    pub async fn reserve_terminal_evidence(
        &self,
        options: TerminalEvidenceReserveOptions,
    ) -> Result<TerminalEvidenceReservationInfo> {
        const OP: &str = "dispatch.terminal-evidence.reserve";
        if options.format_version != 1
            || !matches!(options.producer.as_str(), "scan" | "subscription")
        {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "producer must be scan or subscription and formatVersion must be 1",
            )));
        }
        let maximum_bytes =
            parse_terminal_evidence_maximum(&options.maximum_bytes, OP).map_err(to_napi)?;
        let scope = Self::terminal_evidence_scope_from_input(
            &options.producer,
            &options.scope,
            options.scope_utf16le.as_ref(),
            OP,
        )
        .map_err(to_napi)?;
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        let reservation = ledger
            .reserve(&scope, maximum_bytes)
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?;
        Ok(TerminalEvidenceReservationInfo {
            reservation_id: reservation.reservation_id,
            maximum_bytes: reservation.maximum_bytes.to_string(),
        })
    }

    /// Bind the authenticated host recovery identity before the source can
    /// observe a terminal. This is an ownership operation, not a staging
    /// shortcut: source publication later persists canonical bytes for only
    /// this recipient.
    #[napi(catch_unwind)]
    pub async fn bind_terminal_evidence_recipient(
        &self,
        reservation_id: String,
        recipient: String,
    ) -> Result<()> {
        const OP: &str = "dispatch.terminal-evidence.bind-recipient";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        ledger
            .bind_recipient(&reservation_id, &recipient)
            .map(|_| ())
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))
    }

    /// Commit exactly the bytes supplied by the terminal source. Quota and
    /// storage unavailability remain explicit result states, never a memory
    /// fallback or silently dropped evidence.
    #[napi(catch_unwind)]
    pub async fn commit_terminal_evidence(
        &self,
        options: TerminalEvidenceCommitOptions,
    ) -> Result<TerminalEvidenceCommitInfo> {
        const OP: &str = "dispatch.terminal-evidence.commit";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        let maximum = ledger
            .reservation_maximum_bytes(&options.reservation_id)
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?;
        if options.canonical_bytes.len() as u64 > maximum {
            return Ok(TerminalEvidenceCommitInfo {
                kind: "refused".to_owned(),
                reason: Some("quota-exhausted".to_owned()),
                reference: None,
                byte_length: None,
                digest: None,
                format_version: None,
                durability: None,
            });
        }
        let digest = terminal_digest(&options.digest, OP).map_err(to_napi)?;
        match ledger.commit(&options.reservation_id, &options.canonical_bytes, digest) {
            Ok(committed) => Ok(TerminalEvidenceCommitInfo {
                kind: "committed".to_owned(),
                reason: None,
                reference: Some(committed.reference),
                byte_length: Some(committed.byte_length.to_string()),
                digest: Some(terminal_digest_hex(committed.digest)),
                format_version: Some(u32::from(committed.format_version)),
                durability: Some("committed".to_owned()),
            }),
            Err(ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Quota) => {
                Ok(TerminalEvidenceCommitInfo {
                    kind: "refused".to_owned(),
                    reason: Some("quota-exhausted".to_owned()),
                    reference: None,
                    byte_length: None,
                    digest: None,
                    format_version: None,
                    durability: None,
                })
            }
            Err(
                ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Busy
                | ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Storage(_)
                | ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Corrupt,
            ) => Ok(TerminalEvidenceCommitInfo {
                kind: "refused".to_owned(),
                reason: Some("storage-unavailable".to_owned()),
                reference: None,
                byte_length: None,
                digest: None,
                format_version: None,
                durability: None,
            }),
            Err(error) => Err(to_napi(terminal_evidence_error(error, OP))),
        }
    }

    /// Recover exact committed bytes under the caller's explicit bound.
    #[napi(catch_unwind)]
    pub async fn read_terminal_evidence(
        &self,
        reference: String,
        maximum_bytes: String,
    ) -> Result<TerminalEvidenceReadInfo> {
        const OP: &str = "dispatch.terminal-evidence.read";
        let maximum_bytes = parse_terminal_evidence_maximum(&maximum_bytes, OP).map_err(to_napi)?;
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        match ledger.read(&reference, maximum_bytes) {
            Ok((bytes, digest)) => Ok(TerminalEvidenceReadInfo {
                kind: "committed".to_owned(),
                canonical_bytes: Some(Buffer::from(bytes)),
                digest: Some(terminal_digest_hex(digest)),
            }),
            Err(ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Missing) => {
                Ok(TerminalEvidenceReadInfo {
                    kind: "missing".to_owned(),
                    canonical_bytes: None,
                    digest: None,
                })
            }
            Err(ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Unresolved) => {
                Ok(TerminalEvidenceReadInfo {
                    kind: "unresolved".to_owned(),
                    canonical_bytes: None,
                    digest: None,
                })
            }
            Err(error) => Err(to_napi(terminal_evidence_error(error, OP))),
        }
    }

    /// Relinquish only a transient reservation lease. This frees an unused
    /// reservation, while staged and committed bytes remain durably
    /// recoverable until the authenticated recovery recipient acknowledges
    /// their opaque reference.
    #[napi(catch_unwind)]
    pub async fn release_terminal_evidence(&self, reservation_id: String) -> Result<()> {
        const OP: &str = "dispatch.terminal-evidence.release";
        {
            let joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let owners = self
                .scan_terminal_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let failures = self
                .scan_terminal_failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let owner_failed = owners.iter().any(|(id, binding)| {
                binding.reservation_id == reservation_id
                    && failures.keys().any(|(operation, _)| operation == id)
            });
            if owner_failed
                || joined.failures.contains_key(&reservation_id)
                || joined.local_debts.contains_key(&reservation_id)
            {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "scan terminal stage remains pending recovery",
                )));
            }
        }
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        ledger
            .abandon(&reservation_id)
            .map(|_| ())
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))
    }

    /// Retry only failed source stages when a trusted recovery client explicitly asks.
    #[napi(catch_unwind)]
    pub fn retry_failed_scan_evidence(&self, recipient: String) -> Result<ScanEvidenceRetryInfo> {
        const OP: &str = "dispatch.scan-terminal-retry-stage";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "terminal ledger unavailable",
            ))
        })?;
        let mut retry_failures = Vec::new();
        {
            let mut joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            joined.local_debts.retain(|id, debt| {
                if debt.binding.recipient.as_deref() != Some(recipient.as_str()) {
                    return true;
                }
                match ledger
                    .stage(id, &recipient, &debt.canonical)
                    .and_then(|()| ledger.abandon(id))
                {
                    Ok(_) => false,
                    Err(error) => {
                        retry_failures.push(terminal_evidence_error(error, OP).wire_message());
                        true
                    }
                }
            });
        }
        let mut pending = self
            .pending_scan_terminals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(event) = pending.front().cloned() else {
            return Ok(ScanEvidenceRetryInfo {
                failures: retry_failures,
            });
        };
        let mut joined = self
            .joined_scan_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut owners = self
            .scan_terminal_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut failures = self
            .scan_terminal_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (event.operation_id.as_str().to_owned(), event.sequence);
        if failures.contains_key(&key) {
            if let Some(binding) = owners.get(event.operation_id.as_str()) {
                if binding.recipient.as_deref() == Some(recipient.as_str()) {
                    let operation = binding.terminal_operation.as_deref().ok_or_else(|| {
                        to_napi(DispatchError::new(
                            BleErrorCode::LifecycleInvalidState.as_str(),
                            BleErrorDomain::Stream.as_str(),
                            OP,
                            "missing terminal operation",
                        ))
                    })?;
                    match ledger
                        .stage(
                            &binding.reservation_id,
                            &recipient,
                            &canonical_scan_terminal_bytes(binding, &event, operation),
                        )
                        .and_then(|()| ledger.abandon(&binding.reservation_id))
                    {
                        Ok(_) => {
                            owners.remove(event.operation_id.as_str());
                            failures.remove(&key);
                        }
                        Err(error) => {
                            retry_failures.push(terminal_evidence_error(error, OP).wire_message())
                        }
                    }
                }
            }
        }
        let ids: Vec<String> = joined.failures.keys().cloned().collect();
        for id in ids {
            let Some(binding) = joined.bindings.get(&id) else {
                continue;
            };
            if binding.recipient.as_deref() != Some(recipient.as_str()) {
                continue;
            }
            let operation = binding.terminal_operation.as_deref().ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "missing terminal operation",
                ))
            })?;
            match ledger
                .stage(
                    &id,
                    &recipient,
                    &canonical_scan_terminal_bytes(binding, &event, operation),
                )
                .and_then(|()| ledger.abandon(&id))
            {
                Ok(_) => {
                    joined.bindings.remove(&id);
                    joined.failures.remove(&id);
                }
                Err(error) => {
                    retry_failures.push(terminal_evidence_error(error, OP).wire_message())
                }
            }
        }
        if !owners.contains_key(event.operation_id.as_str()) && joined.bindings.is_empty() {
            pending.pop_front();
        }
        Ok(ScanEvidenceRetryInfo {
            failures: retry_failures,
        })
    }

    /// Retire committed terminal evidence after the authorized recovery
    /// recipient has explicitly acknowledged its opaque reference. Retrying a
    /// completed acknowledgement is idempotent; a failed acknowledgement
    /// leaves the durable bytes and quota intact for a later retry.
    #[napi(catch_unwind)]
    pub async fn acknowledge_recovered_terminal_evidence(
        &self,
        options: TerminalEvidenceRecoveryAcknowledgeOptions,
    ) -> Result<()> {
        const OP: &str = "dispatch.terminal-evidence.recovery-ack";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        ledger
            .acknowledge_recovered(
                &options.lease_id,
                &options.reservation_id,
                &options.reference,
                &options.producer,
                &options.recipient,
            )
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))
    }

    /// Promote exact bytes selected by the host-private recovery lease.
    #[napi(catch_unwind)]
    pub async fn commit_recovered_terminal_evidence(
        &self,
        options: TerminalEvidenceRecoveredCommitOptions,
    ) -> Result<TerminalEvidenceCommitInfo> {
        const OP: &str = "dispatch.terminal-evidence.recover-commit";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        let digest = terminal_digest(&options.digest, OP).map_err(to_napi)?;
        match ledger.commit_recovered(
            &options.lease_id,
            &options.reservation_id,
            &options.canonical_bytes,
            digest,
        ) {
            Ok(committed) => Ok(TerminalEvidenceCommitInfo {
                kind: "committed".to_owned(),
                reason: None,
                reference: Some(committed.reference),
                byte_length: Some(committed.byte_length.to_string()),
                digest: Some(terminal_digest_hex(committed.digest)),
                format_version: Some(u32::from(committed.format_version)),
                durability: Some("committed".to_owned()),
            }),
            Err(ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Quota) => {
                Ok(TerminalEvidenceCommitInfo {
                    kind: "refused".to_owned(),
                    reason: Some("quota-exhausted".to_owned()),
                    reference: None,
                    byte_length: None,
                    digest: None,
                    format_version: None,
                    durability: None,
                })
            }
            Err(
                ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Busy
                | ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Storage(_)
                | ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::Corrupt,
            ) => Ok(TerminalEvidenceCommitInfo {
                kind: "refused".to_owned(),
                reason: Some("storage-unavailable".to_owned()),
                reference: None,
                byte_length: None,
                digest: None,
                format_version: None,
                durability: None,
            }),
            Err(error) => Err(to_napi(terminal_evidence_error(error, OP))),
        }
    }

    /// Trusted-host recovery enumeration. The recipient is chosen by the host
    /// from its authenticated caller identity, never renderer IPC.
    #[napi(catch_unwind)]
    pub async fn recover_terminal_evidence(
        &self,
        options: TerminalEvidenceRecoverOptions,
    ) -> Result<Vec<TerminalEvidenceRecoverableInfo>> {
        const OP: &str = "dispatch.terminal-evidence.recover";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        Ok(ledger
            .recoverable_page_for_lease(
                &options.producer,
                &options.recipient,
                &options.lease_id,
                u32::MAX,
                u64::MAX,
            )
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?
            .entries
            .into_iter()
            .map(terminal_evidence_recoverable_info)
            .collect())
    }

    /// Recovery enumeration that reports contended producer rows instead of
    /// flattening them into an empty successful result.
    #[napi(catch_unwind)]
    pub async fn recover_terminal_evidence_with_status(
        &self,
        options: TerminalEvidenceRecoverOptions,
    ) -> Result<TerminalEvidenceRecoverablePageInfo> {
        const OP: &str = "dispatch.terminal-evidence.recover-status";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        let page = ledger
            .recoverable_page_for_lease_with_contention(
                &options.producer,
                &options.recipient,
                &options.lease_id,
                u32::MAX,
                u64::MAX,
            )
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))?;
        Ok(TerminalEvidenceRecoverablePageInfo {
            entries: page
                .entries
                .into_iter()
                .map(terminal_evidence_recoverable_info)
                .collect(),
            busy: page.busy,
        })
    }

    /// Relinquish only rows claimed by one private recovery controller.
    #[napi(catch_unwind)]
    pub async fn release_terminal_evidence_recovery_lease(&self, lease_id: String) -> Result<()> {
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                "dispatch.terminal-evidence.recover-release",
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        ledger.release_recovery_lease(&lease_id).map_err(|error| {
            to_napi(terminal_evidence_error(
                error,
                "dispatch.terminal-evidence.recover-release",
            ))
        })
    }

    #[napi(catch_unwind)]
    pub async fn stage_terminal_evidence(
        &self,
        reservation_id: String,
        recipient: String,
        canonical_bytes: Buffer,
    ) -> Result<()> {
        const OP: &str = "dispatch.terminal-evidence.stage";
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "trusted terminal evidence storage was not configured",
            ))
        })?;
        ledger
            .stage(&reservation_id, &recipient, canonical_bytes.as_ref())
            .map_err(|error| to_napi(terminal_evidence_error(error, OP)))
    }

    /// List the adapters the OS radio stack exposes, in OS order. A listing
    /// the OS refuses rejects (`adapter.unavailable`); one unreadable
    /// adapter carries its error instead of a label.
    #[napi(catch_unwind)]
    pub async fn list_adapters(bluez_bus: Option<String>) -> Result<Vec<AdapterListingInfo>> {
        let bus = parse_bluez_bus(bluez_bus.as_deref()).map_err(to_napi)?;
        let listing = desktop_runtime()
            .spawn(ubm_desktop::btleplug_backend::list_adapters_on(bus))
            .await
            .map_err(|join| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvariantViolation.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.list-adapters",
                    format!("listing task failed: {join}"),
                ))
            })?
            .map_err(fail)?;
        listing
            .into_iter()
            .map(|entry| {
                let index = u32::try_from(entry.index)
                    .map_err(|_| to_napi(overflow_error("dispatch.list-adapters")))?;
                let (label, error) = match entry.label {
                    Ok(label) => (Some(label), None),
                    Err(error) => (None, Some(DispatchError::from(error).wire_message())),
                };
                Ok(AdapterListingInfo {
                    index,
                    label,
                    error,
                    display_name: entry.display_name,
                    default: entry.default,
                    deployment: entry
                        .deployment
                        .map(|deployment| deployment.as_str().to_owned()),
                })
            })
            .collect()
    }

    /// The adapter label this central runs on (`Adapter::adapter_info`).
    #[napi(catch_unwind)]
    pub async fn adapter_name(&self) -> Result<String> {
        self.central.boundary().adapter_name().await.map_err(fail)
    }

    /// Mint a cancellation ticket for one upcoming operation. Synchronous:
    /// the ticket exists before the operation is called, so an abort racing
    /// the call is recorded, never lost.
    #[napi(catch_unwind)]
    pub fn create_ticket(&self, peer_id: Option<String>) -> Result<String> {
        let received = tokio::time::Instant::now();
        let admission = peer_id
            .as_deref()
            .map(|peer| self.central.admit_gatt(peer))
            .transpose()
            .map_err(fail)?;
        let ordinal = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        let id = format!("ticket-{ordinal}");
        self.tickets("dispatch.create-ticket")
            .map_err(to_napi)?
            .insert(
                id.clone(),
                TicketRegistration {
                    ticket: OpTicket::new(),
                    received,
                    admission,
                },
            );
        Ok(id)
    }

    /// Cancel the operation holding `ticket` (see the type docs). An
    /// unknown ticket rejects `argument.invalid`.
    #[napi(catch_unwind)]
    pub async fn cancel_ticket(&self, ticket: String) -> Result<TicketCancelInfo> {
        let handle = self
            .tickets("dispatch.cancel-ticket")
            .map_err(to_napi)?
            .get(&ticket)
            .map(|registration| registration.ticket.clone())
            .ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.cancel-ticket",
                    format!("unknown ticket {ticket:?}"),
                ))
            })?;
        bump(&self.counters.cancel);
        let ack = self.central.cancel(&handle).await.map_err(fail)?;
        Ok(match ack {
            CancelAck::RecordedBeforeAdmission => TicketCancelInfo {
                outcome: "recorded-before-admission".to_owned(),
                operation_id: None,
                cancel: None,
            },
            CancelAck::Forwarded { operation, outcome } => TicketCancelInfo {
                outcome: "forwarded".to_owned(),
                operation_id: Some(operation.as_str().to_owned()),
                cancel: Some(cancel_info(&outcome)),
            },
            CancelAck::AlreadySettled => TicketCancelInfo {
                outcome: "already-settled".to_owned(),
                operation_id: None,
                cancel: None,
            },
        })
    }

    /// Forget a ticket once its operation settled. Returns whether it was
    /// known.
    #[napi(catch_unwind)]
    pub fn release_ticket(&self, ticket: String) -> Result<bool> {
        Ok(self
            .tickets("dispatch.release-ticket")
            .map_err(to_napi)?
            .remove(&ticket)
            .is_some())
    }

    /// Current adapter power state as the OS reports it (`powered-on` /
    /// `powered-off` / `unknown`, the OS's own answer).
    #[napi(catch_unwind)]
    pub async fn adapter_state(&self, options: Option<ControlOptions>) -> Result<String> {
        let (timeout_ms, ticket) = options.map_or((None, None), |o| (o.timeout_ms, o.ticket));
        let ctl = self
            .control(timeout_ms, ticket.as_deref(), "dispatch.adapter-state")
            .map_err(to_napi)?;
        bump(&self.counters.adapter_state);
        self.central
            .adapter_state(ctl)
            .await
            .map(|state| state.as_str().to_owned())
            .map_err(fail)
    }

    /// Take one adapter event (`null` when none is waiting).
    #[napi(catch_unwind)]
    pub async fn take_adapter_event(&self) -> Result<Option<AdapterEventInfo>> {
        const OP: &str = "dispatch.take-adapter-event";
        let mut receiver = self.adapter.lock().await;
        match receiver.try_recv() {
            Ok(event) => Ok(Some(AdapterEventInfo {
                kind: "state".to_owned(),
                sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
                state: Some(event.state.as_str().to_owned()),
                missed: None,
            })),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => Ok(Some(AdapterEventInfo {
                kind: "lagged".to_owned(),
                sequence: None,
                state: None,
                missed: Some(number_wire(missed, OP).map_err(to_napi)?),
            })),
            Err(TryRecvError::Closed) => Ok(Some(AdapterEventInfo {
                kind: "closed".to_owned(),
                sequence: None,
                state: None,
                missed: None,
            })),
        }
    }

    /// Take one adapter reset (`null` when none is waiting): published after
    /// the core tore down every live resource of the lost adapter.
    #[napi(catch_unwind)]
    pub async fn take_adapter_reset_event(&self) -> Result<Option<AdapterResetEventInfo>> {
        const OP: &str = "dispatch.take-adapter-reset-event";
        let gap = |kind: &str, missed: Option<i64>| AdapterResetEventInfo {
            kind: kind.to_owned(),
            sequence: None,
            power: None,
            adapter_sequence: None,
            cause: None,
            previous: None,
            current: None,
            cancelled_operations: None,
            ended_scan: None,
            released_links: None,
            ended_subscriptions: None,
            release_failures: None,
            missed,
        };
        let mut receiver = self.adapter_resets.lock().await;
        match receiver.try_recv() {
            Ok(event) => adapter_reset_wire(event).map(Some).map_err(to_napi),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => Ok(Some(gap(
                "lagged",
                Some(number_wire(missed, OP).map_err(to_napi)?),
            ))),
            Err(TryRecvError::Closed) => Ok(Some(gap("closed", None))),
        }
    }

    /// The adapter facts the core admits against: power, authorization,
    /// availability and whether a loss is in effect.
    #[napi(catch_unwind)]
    pub fn adapter_status(&self) -> Result<AdapterStatusInfo> {
        let status = self.central.adapter_status();
        Ok(AdapterStatusInfo {
            power: status.power.map(|power| power.as_str().to_owned()),
            authorization: status
                .authorization
                .map(|authorization| authorization.as_str().to_owned()),
            availability: status.availability.as_str().to_owned(),
            lost: status.lost,
        })
    }

    /// Wait at most `withinMs` for a usable adapter (finding 59): resolves
    /// `"powered-on"`, or rejects `capability.unavailable` / `adapter.initialize`
    /// with the `adapter-initialization-timed-out` detail.
    #[napi(catch_unwind)]
    pub async fn await_usable_adapter(&self, within_ms: u32) -> Result<String> {
        self.central
            .await_usable_adapter(std::time::Duration::from_millis(u64::from(within_ms)))
            .await
            .map(|state| state.as_str().to_owned())
            .map_err(fail)
    }

    /// Take one connection-lifecycle event (`null` when none is waiting).
    #[napi(catch_unwind)]
    pub async fn take_lifecycle_event(&self) -> Result<Option<LifecycleEventInfo>> {
        const OP: &str = "dispatch.take-lifecycle-event";
        let mut receiver = self.lifecycle.lock().await;
        match receiver.try_recv() {
            Ok(event) => lifecycle_event_wire(event).map(Some).map_err(to_napi),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => Ok(Some(LifecycleEventInfo {
                kind: "lagged".to_owned(),
                sequence: None,
                peer_id: None,
                peer_key: None,
                connection_generation: None,
                requested: None,
                missed: Some(number_wire(missed, OP).map_err(to_napi)?),
                platform: None,
            })),
            Err(TryRecvError::Closed) => Ok(Some(LifecycleEventInfo {
                kind: "closed".to_owned(),
                sequence: None,
                peer_id: None,
                peer_key: None,
                connection_generation: None,
                requested: None,
                missed: None,
                platform: None,
            })),
        }
    }

    /// Take one graph-less native source diagnostic. It does not represent a
    /// connection or database transition and must never be used to mutate a
    /// peer selected only by UUID.
    #[napi(catch_unwind)]
    pub async fn take_source_uncertainty_event(
        &self,
    ) -> Result<Option<SourceUncertaintyEventInfo>> {
        const OP: &str = "dispatch.take-source-uncertainty-event";
        let mut receiver = self.source_uncertainty.lock().await;
        match receiver.try_recv() {
            Ok(event) => source_uncertainty_event_wire(event)
                .map(Some)
                .map_err(to_napi),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => Ok(Some(SourceUncertaintyEventInfo {
                kind: "lagged".to_owned(),
                sequence: None,
                peer_id: None,
                code: None,
                operation: None,
                detail: None,
                platform: None,
                missed: Some(number_wire(missed, OP).map_err(to_napi)?),
            })),
            Err(TryRecvError::Closed) => Ok(Some(SourceUncertaintyEventInfo {
                kind: "closed".to_owned(),
                sequence: None,
                peer_id: None,
                code: None,
                operation: None,
                detail: None,
                platform: None,
                missed: None,
            })),
        }
    }

    /// The core's capability registration for a desktop platform's OS:
    /// `limited` rows are implemented (deterministic evidence at most),
    /// `unsupported` rows are not. `pairingGeneration` states whether the
    /// host supplies a privileged generation controller.
    #[napi(catch_unwind)]
    pub fn capability_states(
        platform: String,
        pairing_generation: Option<bool>,
    ) -> Result<Vec<CapabilityStateInfo>> {
        let os = desktop_os(&platform).map_err(to_napi)?;
        Ok(
            desktop_capability_states(Some(os), pairing_generation.unwrap_or(false))
                .into_iter()
                .map(|(id, state, limitation)| CapabilityStateInfo {
                    id: id.to_owned(),
                    state: state.as_str().to_owned(),
                    limitation: limitation.map(str::to_owned),
                })
                .collect(),
        )
    }

    /// Actual authority descriptors, including instance-specific refusal reasons.
    #[napi(catch_unwind)]
    pub async fn runtime_capability_states(&self) -> Vec<CapabilityStateInfo> {
        self.central
            .capability_descriptors()
            .await
            .into_iter()
            .map(|row| CapabilityStateInfo {
                id: row.id().to_owned(),
                state: row.state().as_str().to_owned(),
                limitation: if row.limitations().is_empty() {
                    None
                } else {
                    Some(row.limitations().join("; "))
                },
            })
            .collect()
    }

    /// Whether this process may use the adapter, as the OS reports it
    /// (`granted` / `denied` / `restricted` / `not-determined`). A platform
    /// without the concept rejects `capability.unsupported`.
    #[napi(catch_unwind)]
    pub async fn adapter_authorization(&self, options: Option<ControlOptions>) -> Result<String> {
        let (timeout_ms, ticket) = options.map_or((None, None), |o| (o.timeout_ms, o.ticket));
        let ctl = self
            .control(
                timeout_ms,
                ticket.as_deref(),
                "dispatch.adapter-authorization",
            )
            .map_err(to_napi)?;
        bump(&self.counters.adapter_state);
        self.central
            .adapter_authorization(ctl)
            .await
            .map(|authorization| authorization.as_str().to_owned())
            .map_err(fail)
    }

    /// Link-security facts for a known peer.
    #[napi(catch_unwind)]
    pub async fn security_state(&self, options: PeerControlOptions) -> Result<SecurityStateInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.security-state",
            )
            .map_err(to_napi)?;
        bump(&self.counters.security);
        self.central
            .security_state(&options.peer_id, ctl)
            .await
            .map(|state| security_info(&state))
            .map_err(fail)
    }

    /// Pair through the OS ceremony (one ceremony per peer at a time).
    #[napi(catch_unwind)]
    pub async fn pair(&self, options: PairOptions) -> Result<PairOutcomeInfo> {
        let secure_connections =
            parse_secure_connections(options.secure_connections.as_deref()).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.pair",
            )
            .map_err(to_napi)?;
        bump(&self.counters.security);
        let generation_controller = self
            .generation
            .lock()
            .map_err(|_| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvariantViolation.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.pair",
                    "generation controller lock poisoned",
                ))
            })?
            .clone();
        let request = PairRequest {
            secure_connections,
            generation_controller,
        };
        self.central
            .pair(&options.peer_id, request, ctl)
            .await
            .map(pair_outcome_info)
            .map_err(fail)
    }

    /// Cancel the in-flight pairing with a peer; reports what the ceremony
    /// ended as (`cancelled` / `not-pairing` / `paired` / `rejected`).
    #[napi(catch_unwind)]
    pub async fn cancel_pairing(&self, options: PeerControlOptions) -> Result<CancelPairingInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.cancel-pairing",
            )
            .map_err(to_napi)?;
        bump(&self.counters.security);
        let outcome = self
            .central
            .cancel_pairing(&options.peer_id, ctl)
            .await
            .map_err(fail)?;
        Ok(match outcome {
            CancelPairingOutcome::Cancelled => CancelPairingInfo {
                outcome: "cancelled".to_owned(),
                reason: None,
            },
            CancelPairingOutcome::NotPairing => CancelPairingInfo {
                outcome: "not-pairing".to_owned(),
                reason: None,
            },
            CancelPairingOutcome::Paired => CancelPairingInfo {
                outcome: "paired".to_owned(),
                reason: None,
            },
            CancelPairingOutcome::Rejected(reason) => CancelPairingInfo {
                outcome: "rejected".to_owned(),
                reason,
            },
        })
    }

    /// Install the host's privileged pairing-generation controller
    /// (`read(adapterId) -> Promise<generation>`, `set(adapterId,
    /// generation) -> Promise<void>`). Used only for a pair directing
    /// `secureConnections`; the core restores the previous generation after
    /// the ceremony. The functions do not keep the process alive.
    #[napi(catch_unwind)]
    pub fn install_pairing_generation_controller(
        &self,
        env: Env,
        mut read: ThreadsafeFunction<String, ErrorStrategy::Fatal>,
        mut set: ThreadsafeFunction<(String, String), ErrorStrategy::Fatal>,
    ) -> Result<()> {
        read.unref(&env)?;
        set.unref(&env)?;
        let controller: Arc<dyn PairingGenerationController> =
            Arc::new(JsGenerationController { read, set });
        *self.generation.lock().map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvariantViolation.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.install-pairing-generation-controller",
                "generation controller lock poisoned",
            ))
        })? = Some(controller);
        Ok(())
    }

    /// Remove the OS bond with a peer (`unpaired` / `already-unpaired`).
    #[napi(catch_unwind)]
    pub async fn unpair(&self, options: PeerControlOptions) -> Result<String> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.unpair",
            )
            .map_err(to_napi)?;
        bump(&self.counters.security);
        let outcome = self
            .central
            .unpair(&options.peer_id, ctl)
            .await
            .map_err(fail)?;
        Ok(match outcome {
            UnpairOutcome::Unpaired => "unpaired".to_owned(),
            UnpairOutcome::AlreadyUnpaired => "already-unpaired".to_owned(),
        })
    }

    /// Install the host's wake callback: called (coalesced, from the JS
    /// thread) whenever the central queues new work for the host to take.
    /// It does not keep the process alive; `close` removes it.
    #[napi(catch_unwind)]
    pub fn set_event_waker(&self, env: Env, wake: JsFunction) -> Result<()> {
        let pending = Arc::clone(&self.waker.pending);
        let mut function: ThreadsafeFunction<(), ErrorStrategy::Fatal> = wake
            .create_threadsafe_function(0, move |_context: ThreadSafeCallContext<()>| {
                pending.store(false, Ordering::SeqCst);
                Ok(Vec::<u32>::new())
            })?;
        function.unref(&env)?;
        *self.waker.function.lock().map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvariantViolation.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.set-event-waker",
                "event waker lock poisoned",
            ))
        })? = Some(Box::new(function));
        Ok(())
    }

    /// Wakes that could not be queued to the host since open.
    #[napi(catch_unwind)]
    pub fn event_wake_failures(&self) -> Result<i64> {
        number_wire(
            self.waker.failures.load(Ordering::Relaxed),
            "dispatch.event-wake-failures",
        )
        .map_err(to_napi)
    }

    /// Take one link-security event (`null` when none is waiting).
    #[napi(catch_unwind)]
    pub async fn take_security_event(&self) -> Result<Option<SecurityEventInfo>> {
        const OP: &str = "dispatch.take-security-event";
        let mut receiver = self.security.lock().await;
        match receiver.try_recv() {
            Ok(event) => Ok(Some(SecurityEventInfo {
                kind: "state".to_owned(),
                sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
                peer_id: Some(event.peer_id),
                state: Some(security_info(&event.state)),
                missed: None,
            })),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => Ok(Some(SecurityEventInfo {
                kind: "lagged".to_owned(),
                sequence: None,
                peer_id: None,
                state: None,
                missed: Some(number_wire(missed, OP).map_err(to_napi)?),
            })),
            Err(TryRecvError::Closed) => Ok(Some(SecurityEventInfo {
                kind: "closed".to_owned(),
                sequence: None,
                peer_id: None,
                state: None,
                missed: None,
            })),
        }
    }

    /// Resolve an out-of-band LE address to a known radio peer id.
    #[napi(catch_unwind)]
    pub async fn resolve_address(&self, options: ResolveAddressOptions) -> Result<String> {
        let address_type = parse_address_type(&options.address_type).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.resolve-address",
            )
            .map_err(to_napi)?;
        bump(&self.counters.resolve_address);
        self.central
            .resolve_address(&options.address, address_type, ctl)
            .await
            .map_err(fail)
    }

    /// LE address type of a known peer (`null` when the OS does not say).
    #[napi(catch_unwind)]
    pub async fn address_type(&self, options: PeerControlOptions) -> Result<Option<String>> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.address-type",
            )
            .map_err(to_napi)?;
        self.central
            .address_type(&options.peer_id, ctl)
            .await
            .map(|kind| kind.map(|kind| kind.as_str().to_owned()))
            .map_err(fail)
    }

    /// The largest single write the link accepts for one mode — the limit
    /// `write` enforces. An unmeasured limit is `capability.unavailable`.
    #[napi(catch_unwind)]
    pub async fn maximum_write_length(&self, options: MaximumWriteLengthOptions) -> Result<i64> {
        const OP: &str = "dispatch.maximum-write-length";
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(options.timeout_ms, options.ticket.as_deref(), OP)
            .map_err(to_napi)?;
        bump(&self.counters.maximum_write_length);
        let length = self
            .central
            .maximum_write_length(
                &options.peer_id,
                &options.lease,
                &selector,
                options.with_response,
                ctl,
            )
            .await
            .map_err(fail)?;
        number_wire(length, OP).map_err(to_napi)
    }

    /// The link's largest single write for one mode, without a discovered
    /// database (legacy `maximumWriteValueLength(for:)` on the peripheral,
    /// finding 65). An unmeasured limit is `capability.unavailable`.
    #[napi(catch_unwind)]
    pub async fn connection_maximum_write_length(
        &self,
        options: ConnectionMaximumWriteLengthOptions,
    ) -> Result<i64> {
        const OP: &str = "dispatch.connection-maximum-write-length";
        let ctl = self
            .control(options.timeout_ms, options.ticket.as_deref(), OP)
            .map_err(to_napi)?;
        bump(&self.counters.maximum_write_length);
        let length = self
            .central
            .connection_maximum_write_length(
                &options.peer_id,
                &options.lease,
                options.with_response,
                ctl,
            )
            .await
            .map_err(fail)?;
        number_wire(length, OP).map_err(to_napi)
    }

    /// The vendored btleplug patches this binary links (`UBM_PATCHES.md`),
    /// in their build order: the release evidence that the parity patches
    /// are in (findings 60-63, 68).
    #[napi(catch_unwind)]
    pub fn vendored_btleplug_patches() -> Result<Vec<String>> {
        Ok(ubm_desktop::btleplug_backend::vendored_btleplug_patches()
            .into_iter()
            .map(str::to_owned)
            .collect())
    }

    #[napi(catch_unwind)]
    pub async fn request_priority(&self, options: PriorityOptions) -> Result<bool> {
        use ubm_desktop::boundary::ConnectionPriority;
        const OP: &str = "dispatch.request-priority";
        let priority = match options.priority.as_str() {
            "balanced" => ConnectionPriority::Balanced,
            "high-throughput" => ConnectionPriority::HighThroughput,
            "low-power" => ConnectionPriority::LowPower,
            _ => {
                return Err(fail(
                    DesktopError::new(BleErrorCode::ArgumentInvalid, BleErrorDomain::Core, OP)
                        .with_detail("unknown connection priority"),
                ));
            }
        };
        let ctl = self
            .control(options.timeout_ms, options.ticket.as_deref(), OP)
            .map_err(to_napi)?;
        self.central
            .request_priority(&options.peer_id, &options.lease, priority, ctl)
            .await
            .map_err(fail)
    }

    /// Current TX and RX PHY; a read does not request PHY selection.
    #[napi(catch_unwind)]
    pub async fn read_phy(&self, options: LeaseOptions) -> Result<ConnectionPhyInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.read-phy",
            )
            .map_err(to_napi)?;
        let measured = self
            .central
            .read_phy(&options.peer_id, &options.lease, ctl)
            .await
            .map_err(fail)?;
        Ok(ConnectionPhyInfo {
            tx_phy: measured.tx_phy.as_str().to_owned(),
            rx_phy: measured.rx_phy.as_str().to_owned(),
        })
    }

    /// Observed connection parameters for the lease's link. Interval and
    /// supervision timeout are microseconds.
    #[napi(catch_unwind)]
    pub async fn connection_parameters(
        &self,
        options: ConnectionParameterOptions,
    ) -> Result<ConnectionParametersInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.connection-parameters",
            )
            .map_err(to_napi)?;
        let params = if options.observation_watch.unwrap_or(false) {
            self.central
                .connection_parameters_watch_initial(&options.peer_id, &options.lease, ctl)
                .await
        } else {
            self.central
                .connection_parameters(&options.peer_id, &options.lease, ctl)
                .await
        }
        .map_err(fail)?;
        Ok(ConnectionParametersInfo {
            interval_us: params.interval_us,
            latency: u32::from(params.latency),
            supervision_timeout_us: params.supervision_timeout_us,
        })
    }

    /// Take one connection-parameter report (`null` when none is waiting).
    #[napi(catch_unwind)]
    pub async fn take_connection_parameter_event(
        &self,
    ) -> Result<Option<ConnectionParametersEventInfo>> {
        const OP: &str = "dispatch.take-connection-parameter-event";
        let mut receiver = self.connection_parameters.lock().await;
        let gap = |kind: &str, missed: Option<i64>| ConnectionParametersEventInfo {
            kind: kind.to_owned(),
            sequence: None,
            peer_id: None,
            connection_generation: None,
            interval_us: None,
            latency: None,
            supervision_timeout_us: None,
            missed,
            error: None,
        };
        let mut retained = self.retained_parameter_failures.lock().await;
        let next = retained.pop_front().map_or_else(|| receiver.try_recv(), Ok);
        match next {
            Ok(event) => {
                if event.missed != 0 {
                    retained
                        .extend(retain_parameter_failures_at_fence(&mut receiver).map_err(fail)?);
                }
                Ok(Some(ConnectionParametersEventInfo {
                    kind: if event.error.is_some() {
                        "source-failed"
                    } else if event.missed != 0 {
                        "lagged"
                    } else {
                        "state"
                    }
                    .to_owned(),
                    sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
                    peer_id: Some(event.peer_id),
                    connection_generation: event.connection_generation,
                    interval_us: (event.error.is_none() && event.missed == 0)
                        .then_some(event.interval_us),
                    latency: (event.error.is_none() && event.missed == 0)
                        .then_some(u32::from(event.latency)),
                    supervision_timeout_us: (event.error.is_none() && event.missed == 0)
                        .then_some(event.supervision_timeout_us),
                    missed: (event.missed != 0)
                        .then(|| number_wire(event.missed, OP))
                        .transpose()
                        .map_err(to_napi)?,
                    error: event
                        .error
                        .map(|error| DispatchError::from(error).wire_message()),
                }))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => {
                // Reconciliation reads current state before polling again.
                // Retained pre-gap records cannot follow that fresh snapshot.
                retained.extend(retain_parameter_failures_at_fence(&mut receiver).map_err(fail)?);
                Ok(Some(gap(
                    "lagged",
                    Some(number_wire(missed, OP).map_err(to_napi)?),
                )))
            }
            Err(TryRecvError::Closed) => Ok(Some(gap("closed", None))),
        }
    }

    /// Whether the lease's link can take a write without response now.
    #[napi(catch_unwind)]
    pub async fn write_readiness(&self, options: LeaseOptions) -> Result<bool> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.write-readiness",
            )
            .map_err(to_napi)?;
        self.central
            .write_readiness(&options.peer_id, &options.lease, ctl)
            .await
            .map_err(fail)
    }

    /// Take one write-readiness report (`null` when none is waiting).
    #[napi(catch_unwind)]
    pub async fn take_write_readiness_event(&self) -> Result<Option<WriteReadinessEventInfo>> {
        const OP: &str = "dispatch.take-write-readiness-event";
        let mut receiver = self.write_readiness.lock().await;
        let gap = |kind: &str, missed: Option<i64>| WriteReadinessEventInfo {
            kind: kind.to_owned(),
            sequence: None,
            peer_id: None,
            connection_generation: None,
            ready: None,
            missed,
        };
        match receiver.try_recv() {
            Ok(event) => Ok(Some(WriteReadinessEventInfo {
                kind: "state".to_owned(),
                sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
                peer_id: Some(event.peer_id),
                connection_generation: event.connection_generation,
                ready: Some(event.ready),
                missed: None,
            })),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(missed)) => {
                // Reconciliation reads current state before polling again.
                // Retained pre-gap records cannot follow that fresh snapshot.
                *receiver = receiver.resubscribe();
                Ok(Some(gap(
                    "lagged",
                    Some(number_wire(missed, OP).map_err(to_napi)?),
                )))
            }
            Err(TryRecvError::Closed) => Ok(Some(gap("closed", None))),
        }
    }

    /// Take one OS-ended scan report (`null` when none is waiting). The
    /// core already settled the scan and released its owner.
    #[napi(catch_unwind)]
    pub async fn take_scan_terminal_event(&self) -> Result<Option<ScanTerminalEventInfo>> {
        const OP: &str = "dispatch.take-scan-terminal-event";
        let mut receiver = self.scan_terminals.lock().await;
        let gap = |kind: &str, missed: Option<i64>| ScanTerminalEventInfo {
            kind: kind.to_owned(),
            sequence: None,
            operation_id: None,
            aborted: None,
            requested_stop: None,
            detail: None,
            terminal_evidence: None,
            joined_terminal_evidence: None,
            stage_failure: None,
            missed,
        };
        let event = if let Some(event) = self
            .pending_scan_terminals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            event
        } else {
            loop {
                match receiver.try_recv() {
                    Ok(event) => {
                        let mut retained = self
                            .retained_scan_terminal_sequences
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        // Broadcast delivery is ordered. Receiving sequence N
                        // proves only retained copies below N were lost; N
                        // and later copies remain capable of being delivered.
                        retained.retain(|(_, sequence)| *sequence >= event.sequence);
                        if retained
                            .remove(&(event.operation_id.as_str().to_owned(), event.sequence))
                        {
                            continue;
                        }
                        break event;
                    }
                    Err(TryRecvError::Empty) => return Ok(None),
                    Err(TryRecvError::Lagged(missed)) => {
                        return Ok(Some(gap(
                            "lagged",
                            Some(number_wire(missed, OP).map_err(to_napi)?),
                        )));
                    }
                    Err(TryRecvError::Closed) => {
                        self.retained_scan_terminal_sequences
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clear();
                        return Ok(Some(gap("closed", None)));
                    }
                }
            }
        };
        let joined_info = {
            let joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if joined.operation_id.as_deref() == Some(event.operation_id.as_str()) {
                joined
                    .bindings
                    .values()
                    .map(|binding| JoinedScanTerminalEvidenceInfo {
                        scope: TerminalEvidenceScopeInput {
                            manager_id: binding.scope.manager_id.clone(),
                            operation_id: binding.scope.operation_id.clone(),
                            incarnation: binding.scope.incarnation.clone(),
                        },
                        reservation_id: binding.reservation_id.clone(),
                        pending_token: format!(
                            "scan-joined:{}:{}:{}",
                            event.operation_id.as_str(),
                            event.sequence,
                            binding.reservation_id
                        ),
                        stage_failure: joined.failures.get(&binding.reservation_id).cloned(),
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        };
        if let Some(error) = (ScanTerminalRetention {
            ledger: self.terminal_evidence.clone(),
            bindings: Arc::clone(&self.scan_terminal_evidence),
            joined: Arc::clone(&self.joined_scan_evidence),
            pending: Arc::clone(&self.pending_scan_terminals),
            retained: Arc::clone(&self.retained_scan_terminal_sequences),
            failures: Arc::clone(&self.scan_terminal_failures),
        })
        .take_failure(&event)
        {
            self.pending_scan_terminals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_front(event.clone());
            return Ok(Some(ScanTerminalEventInfo {
                kind: "stage-failed".to_owned(),
                sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
                operation_id: Some(event.operation_id.as_str().to_owned()),
                aborted: Some(event.aborted),
                requested_stop: Some(event.sequence == 0),
                detail: Some(event.detail),
                terminal_evidence: None,
                joined_terminal_evidence: Some(joined_info),
                stage_failure: Some(error.wire_message()),
                missed: None,
            }));
        }
        let binding = self
            .scan_terminal_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(event.operation_id.as_str())
            .cloned();
        // A destructive broadcast receive must not become an acknowledgement:
        // the exact terminal remains first until its JS canonical commit is
        // confirmed with the token below.
        if binding.is_some() || !joined_info.is_empty() {
            self.pending_scan_terminals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_front(event.clone());
        }
        Ok(Some(ScanTerminalEventInfo {
            kind: "terminal".to_owned(),
            sequence: Some(number_wire(event.sequence, OP).map_err(to_napi)?),
            operation_id: Some(event.operation_id.as_str().to_owned()),
            aborted: Some(event.aborted),
            requested_stop: Some(event.sequence == 0),
            detail: Some(event.detail),
            terminal_evidence: binding.map(|binding| TerminalEvidencePendingInfo {
                reservation_id: binding.reservation_id,
                pending_token: format!("scan:{}:{}", event.operation_id.as_str(), event.sequence),
            }),
            joined_terminal_evidence: Some(joined_info),
            stage_failure: None,
            missed: None,
        }))
    }

    /// Acknowledge exactly the scan terminal whose canonical bytes JavaScript
    /// committed. A refusal or failed commit deliberately leaves it pending.
    #[napi(catch_unwind)]
    pub fn acknowledge_terminal_evidence(
        &self,
        options: TerminalEvidenceAcknowledgeOptions,
    ) -> Result<()> {
        const OP: &str = "dispatch.terminal-evidence.acknowledge";
        let mut pending = self
            .pending_scan_terminals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(event) = pending.front() else {
            drop(pending);
            let mut subscriptions = self.pending_subscription_terminals.lock().map_err(|_| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "subscription terminal lock failed",
                ))
            })?;
            let key = subscriptions.iter().find_map(|(key, value)| {
                (format!("subscription:{}", value.binding.reservation_id) == options.pending_token)
                    .then(|| key.clone())
            });
            let Some(key) = key else {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "no terminal evidence is pending",
                )));
            };
            subscriptions.remove(&key);
            self.subscription_terminal_evidence
                .lock()
                .map_err(|_| {
                    to_napi(DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Stream.as_str(),
                        OP,
                        "subscription binding lock failed",
                    ))
                })?
                .remove(&key);
            return Ok(());
        };
        let expected = format!("scan:{}:{}", event.operation_id.as_str(), event.sequence);
        let joined_prefix = format!(
            "scan-joined:{}:{}:",
            event.operation_id.as_str(),
            event.sequence
        );
        if let Some(reservation_id) = options.pending_token.strip_prefix(&joined_prefix) {
            let mut joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if joined.failures.contains_key(reservation_id)
                || joined.bindings.remove(reservation_id).is_none()
            {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::OwnershipDenied.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "joined terminal evidence token is not pending",
                )));
            }
            let remaining = !joined.bindings.is_empty();
            drop(joined);
            let has_owner = self
                .scan_terminal_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(event.operation_id.as_str());
            if !remaining && !has_owner {
                pending.pop_front();
            }
            return Ok(());
        }
        if options.pending_token != expected {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::OwnershipDenied.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "terminal evidence token does not own the pending terminal",
            )));
        }
        let operation_id = event.operation_id.as_str().to_owned();
        let sequence = event.sequence;
        let has_joined = !self
            .joined_scan_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bindings
            .is_empty();
        if !has_joined {
            pending.pop_front();
        }
        drop(pending);
        self.scan_terminal_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(operation_id.clone(), sequence));
        self.scan_terminal_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&operation_id);
        Ok(())
    }

    /// Relinquish live delivery after failure; durable staged or committed rows stay in recovery.
    #[napi(catch_unwind)]
    pub fn release_scan_terminal_to_recovery(&self, pending_token: String) -> Result<()> {
        const OP: &str = "dispatch.scan-terminal-to-recovery";
        let mut pending = self
            .pending_scan_terminals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let event = pending.front().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "no terminal is pending",
            ))
        })?;
        let operation_id = event.operation_id.as_str().to_owned();
        let owner = format!("scan:{}:{}", operation_id, event.sequence);
        let prefix = format!("scan-joined:{}:{}:", operation_id, event.sequence);
        if pending_token == owner {
            if self
                .scan_terminal_failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&(operation_id.clone(), event.sequence))
            {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "owner terminal has not staged",
                )));
            }
            if self
                .scan_terminal_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&operation_id)
                .is_none()
            {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::OwnershipDenied.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "owner terminal is not pending",
                )));
            }
        } else if let Some(reservation) = pending_token.strip_prefix(&prefix) {
            let mut joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if joined.failures.contains_key(reservation) {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "joined terminal has not staged",
                )));
            }
            if joined.bindings.remove(reservation).is_none() {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::OwnershipDenied.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "joined terminal is not pending",
                )));
            }
            joined.failures.remove(reservation);
        } else {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::OwnershipDenied.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "invalid terminal token",
            )));
        }
        let has_owner = self
            .scan_terminal_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&operation_id);
        let has_joined = !self
            .joined_scan_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bindings
            .is_empty();
        if !has_owner && !has_joined {
            pending.pop_front();
        }
        Ok(())
    }

    /// Every resolved radio peer with the core's connection facts, ordered
    /// by radio peer id (the lifecycle re-read after a lag, N5).
    #[napi(catch_unwind)]
    pub async fn peer_records(&self) -> Result<Vec<PeerRecordInfo>> {
        Ok(self
            .central
            .peer_records()
            .await
            .into_iter()
            .map(|record| PeerRecordInfo {
                peer_id: record.peer_id,
                peer_key: record.peer_key,
                connection_state: record
                    .connection_state
                    .map(|state| state.as_str().to_owned()),
                connection_generation: record.connection_generation,
                database_generation: record.database_generation,
                database_state: record.database_state.map(|state| state.as_str().to_owned()),
            })
            .collect())
    }

    #[napi(catch_unwind)]
    pub async fn known_directory_peers(
        &self,
        options: Option<ControlOptions>,
    ) -> Result<Vec<DirectoryPeerInfo>> {
        let (timeout, ticket) =
            options.map_or((None, None), |options| (options.timeout_ms, options.ticket));
        let ctl = self
            .control(timeout, ticket.as_deref(), "dispatch.peers-known")
            .map_err(to_napi)?;
        self.central
            .known_directory_peers(ctl)
            .await
            .map(|peers| peers.into_iter().map(DirectoryPeerInfo::from).collect())
            .map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn connected_peers(
        &self,
        options: ConnectedPeersOptions,
    ) -> Result<Vec<DirectoryPeerInfo>> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "peers.connected",
            )
            .map_err(to_napi)?;
        self.central
            .connected_peers(&options.services, ctl)
            .await
            .map(|peers| peers.into_iter().map(DirectoryPeerInfo::from).collect())
            .map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn bonded_peers(&self, options: ControlOptions) -> Result<Vec<DirectoryPeerInfo>> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "peers.bonded",
            )
            .map_err(to_napi)?;
        self.central
            .bonded_peers(ctl)
            .await
            .map(|peers| peers.into_iter().map(DirectoryPeerInfo::from).collect())
            .map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn resolve_peer(
        &self,
        options: PeerControlOptions,
    ) -> Result<Option<DirectoryPeerInfo>> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "peers.resolve",
            )
            .map_err(to_napi)?;
        self.central
            .resolve_peer(&options.peer_id, ctl)
            .await
            .map(|peer| peer.map(DirectoryPeerInfo::from))
            .map_err(fail)
    }

    /// The core operation id of the scan this central owns, or `null` when
    /// none is owned. This includes retained cleanup debt.
    #[napi(catch_unwind)]
    pub fn active_scan_id(&self) -> Result<Option<String>> {
        Ok(self
            .central
            .active_scan_id()
            .map(|id| id.as_str().to_owned()))
    }

    /// The core operation id of the scan the radio can still be producing
    /// for, or `null` when none is operational. An OS-ended scan can retain
    /// callback-fence cleanup debt without remaining an operational scan.
    #[napi(catch_unwind)]
    pub fn operational_scan_id(&self) -> Result<Option<String>> {
        Ok(self
            .central
            .operational_scan_id()
            .map(|id| id.as_str().to_owned()))
    }

    /// Rust-side execution counts for this central.
    #[napi(catch_unwind)]
    pub fn dispatch_counters(&self) -> Result<DispatchCountersInfo> {
        self.counters.wire().map_err(to_napi)
    }

    /// Start a scan; the session carries the backing core op id.
    #[napi(catch_unwind)]
    pub async fn start_scan(&self, options: ScanOptions) -> Result<ScanSessionInfo> {
        use ubm_desktop::boundary::{WindowsScanOptions, WindowsScanningMode};
        // This happens before control/admission and therefore before the
        // radio can observe an active scan.  A missing, released, or foreign
        // reservation is a refusal, not a best-effort diagnostic.
        let terminal_evidence = self
            .attach_terminal_evidence_scope(
                "scan",
                options.terminal_evidence_scope.as_ref(),
                options.terminal_evidence_scope_utf16le.as_ref(),
                "dispatch.scan-start",
            )
            .map_err(to_napi)?;
        let terminal_evidence = self
            .configure_terminal_evidence(
                terminal_evidence,
                options.terminal_evidence_operation.as_deref(),
                "dispatch.scan-start",
            )
            .map_err(to_napi)?;
        let windows = if options.winrt_scanning_mode.is_some()
            || options.winrt_allow_extended_advertisements.is_some()
        {
            Some(WindowsScanOptions {
                mode: match options.winrt_scanning_mode.as_deref().unwrap_or("active") {
                    "active" => WindowsScanningMode::Active,
                    "passive" => WindowsScanningMode::Passive,
                    "none" => WindowsScanningMode::None,
                    _ => {
                        return Err(fail(DesktopError::new(
                            BleErrorCode::ArgumentInvalid,
                            BleErrorDomain::Scan,
                            "dispatch.scan-mode",
                        )));
                    }
                },
                allow_extended_advertisements: options
                    .winrt_allow_extended_advertisements
                    .unwrap_or(false),
            })
        } else {
            None
        };
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.scan-start",
            )
            .map_err(to_napi)?;
        let duplicates =
            scan_duplicate_policy(options.duplicate_policy.as_deref()).map_err(to_napi)?;
        let service_uuids = options.service_uuids.unwrap_or_default();
        let refs: Vec<&str> = service_uuids.iter().map(String::as_str).collect();
        bump(&self.counters.scan_start);
        let bindings = Arc::clone(&self.scan_terminal_evidence);
        let joined = Arc::clone(&self.joined_scan_evidence);
        let admitted_id = Arc::new(StdMutex::new(None::<String>));
        let admitted_for_hook = Arc::clone(&admitted_id);
        let result = self
            .central
            .start_scan_platform_with_admission(
                &options.owner,
                &refs,
                duplicates,
                options.local_name_prefix.as_deref(),
                windows,
                ctl,
                move |id| {
                    let mut joined = joined.lock().unwrap_or_else(PoisonError::into_inner);
                    if !joined.bindings.is_empty() || !joined.local_debts.is_empty() {
                        return Err(DesktopError::new(
                            BleErrorCode::LifecycleInvalidState,
                            BleErrorDomain::Stream,
                            "scan.start",
                        )
                        .with_detail("joined scan terminal evidence remains pending"));
                    }
                    joined.operation_id = Some(id.as_str().to_owned());
                    joined.ended = false;
                    joined.failures.clear();
                    *admitted_for_hook
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(id.as_str().to_owned());
                    if let Some(binding) = terminal_evidence {
                        bindings
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(id.as_str().to_owned(), binding);
                    }
                    Ok(())
                },
            )
            .await;
        let session = match result {
            Ok(session) => session,
            Err(error) => {
                if let Some(id) = admitted_id
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    let mut joined = self
                        .joined_scan_evidence
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if joined.operation_id.as_deref() == Some(id.as_str()) && !joined.ended {
                        joined.ended = true;
                        self.scan_terminal_evidence
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                    }
                }
                return Err(fail(error));
            }
        };
        Ok(ScanSessionInfo {
            operation_id: session.operation_id().as_str().to_owned(),
        })
    }

    #[napi(catch_unwind)]
    pub fn attach_joined_scan_evidence(&self, options: JoinedScanEvidenceOptions) -> Result<()> {
        const OP: &str = "dispatch.scan-join-evidence";
        let binding = self
            .attach_terminal_evidence_scope(
                "scan",
                Some(&options.scope),
                options.scope_utf16le.as_ref(),
                OP,
            )
            .map_err(to_napi)?;
        let binding = self
            .configure_terminal_evidence(binding, options.terminal_operation.as_deref(), OP)
            .map_err(to_napi)?
            .ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::ProtocolViolation.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "terminal evidence scope was not configured",
                ))
            })?;
        self.central
            .with_operational_scan(&options.operation_id, || {
                let mut joined = self
                    .joined_scan_evidence
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if joined.operation_id.as_deref() != Some(options.operation_id.as_str())
                    || joined.ended
                    || joined.bindings.contains_key(&binding.reservation_id)
                {
                    return Err(to_napi(DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Scan.as_str(),
                        OP,
                        "scan is terminal or evidence is already attached",
                    )));
                }
                joined
                    .bindings
                    .insert(binding.reservation_id.clone(), binding);
                Ok(())
            })
            .unwrap_or_else(|| {
                Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Scan.as_str(),
                    OP,
                    "scan is not operational",
                )))
            })
    }

    #[napi(catch_unwind)]
    pub fn joined_scan_local_debt(&self, options: JoinedScanEvidenceOptions) -> Result<bool> {
        let scope = Self::terminal_evidence_scope_from_input(
            "scan",
            &options.scope,
            options.scope_utf16le.as_ref(),
            "dispatch.scan-local-debt",
        )
        .map_err(to_napi)?;
        let joined = self
            .joined_scan_evidence
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(
            joined.operation_id.as_deref() == Some(options.operation_id.as_str())
                && joined
                    .local_debts
                    .values()
                    .any(|debt| debt.binding.scope == scope),
        )
    }

    #[napi(catch_unwind)]
    pub fn detach_joined_scan_evidence(
        &self,
        options: JoinedScanEvidenceOptions,
    ) -> Result<TerminalEvidenceReceiptInfo> {
        const OP: &str = "dispatch.scan-detach-evidence";
        let scope = Self::terminal_evidence_scope_from_input(
            "scan",
            &options.scope,
            options.scope_utf16le.as_ref(),
            OP,
        )
        .map_err(to_napi)?;
        let ledger = self.terminal_evidence().ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::CapabilityUnsupported.as_str(),
                BleErrorDomain::Stream.as_str(),
                OP,
                "terminal ledger unavailable",
            ))
        })?;
        {
            let mut joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if joined.operation_id.as_deref() == Some(options.operation_id.as_str()) {
                let debt = joined.local_debts.iter().find_map(|(id, debt)| {
                    (debt.binding.scope == scope).then(|| (id.clone(), debt.clone()))
                });
                if let Some((id, debt)) = debt {
                    let receipt = commit_joined_release(&ledger, &debt)?;
                    joined.local_debts.remove(&id);
                    return Ok(receipt);
                }
            }
        }
        let detach = || {
            let mut joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut owners = self
                .scan_terminal_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let binding = if options.owner_lease == Some(true) {
                owners
                    .get(&options.operation_id)
                    .filter(|binding| binding.scope == scope)
                    .cloned()
            } else {
                joined
                    .bindings
                    .values()
                    .find(|binding| binding.scope == scope)
                    .cloned()
            };
            let binding = binding
                .filter(|_| {
                    joined.operation_id.as_deref() == Some(options.operation_id.as_str())
                        && !joined.ended
                })
                .ok_or_else(|| {
                    to_napi(DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Scan.as_str(),
                        OP,
                        "scan evidence is terminal or not attached",
                    ))
                })?;
            let id = binding.reservation_id.clone();
            let canonical = canonical_joined_local_terminal(
                &binding,
                &options.operation_id,
                options.local_terminal.as_ref(),
            )?;
            if options.owner_lease == Some(true) {
                owners.remove(&options.operation_id);
            } else {
                joined.bindings.remove(&id);
            }
            let debt = LocalScanDebt { binding, canonical };
            joined.local_debts.insert(id.clone(), debt.clone());
            let receipt = commit_joined_release(&ledger, &debt)?;
            joined.local_debts.remove(&id);
            Ok(receipt)
        };
        let outcome = if options.source_stopped == Some(true) {
            self.central
                .with_stopped_scan(&options.operation_id, detach)
        } else {
            self.central
                .with_operational_scan(&options.operation_id, detach)
        };
        outcome.unwrap_or_else(|| {
            Err(to_napi(DispatchError::new(
                BleErrorCode::LifecycleInvalidState.as_str(),
                BleErrorDomain::Scan.as_str(),
                OP,
                "scan source is terminal or changing",
            )))
        })
    }

    /// Stop the scan `operationId` names (the id `startScan` returned).
    /// Resolves `"stopped"` once the OS confirmed the stop, or
    /// `"not-active"` when this central holds no scan under that id (a
    /// stale id never stops a newer scan). A failed stop rejects and keeps
    /// the scan: calling again retries the OS stop.
    #[napi(catch_unwind)]
    pub async fn stop_scan(
        &self,
        operation_id: String,
        options: Option<ControlOptions>,
    ) -> Result<String> {
        let (timeout_ms, ticket) = options.map_or((None, None), |o| (o.timeout_ms, o.ticket));
        let ctl = self
            .control(timeout_ms, ticket.as_deref(), "dispatch.scan-stop")
            .map_err(to_napi)?;
        let id = OperationId::new(operation_id).map_err(|error| to_napi(error.into()))?;
        bump(&self.counters.scan_stop);
        let result = self.central.stop_scan(&id, ctl).await.map_err(fail)?;
        let stage_requested = self
            .central
            .with_stopped_scan(id.as_str(), || {
                let mut joined = self
                    .joined_scan_evidence
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if joined.operation_id.as_deref() != Some(id.as_str()) || joined.ended {
                    return false;
                }
                joined.ended = true;
                !joined.bindings.is_empty()
                    || self
                        .scan_terminal_evidence
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains_key(id.as_str())
            })
            .ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Scan.as_str(),
                    "dispatch.scan-stop",
                    "scan terminal or adapter reset is still settling",
                ))
            })?;
        if stage_requested {
            (ScanTerminalRetention {
                ledger: self.terminal_evidence.clone(),
                bindings: Arc::clone(&self.scan_terminal_evidence),
                joined: Arc::clone(&self.joined_scan_evidence),
                pending: Arc::clone(&self.pending_scan_terminals),
                retained: Arc::clone(&self.retained_scan_terminal_sequences),
                failures: Arc::clone(&self.scan_terminal_failures),
            })
            .retain(ScanTerminalEvent {
                sequence: 0,
                operation_id: id,
                aborted: false,
                detail: String::new(),
            });
            self.waker.wake();
        }
        Ok(scan_stop_wire(result))
    }

    /// Take one queued observation (`null` when the queue is empty).
    #[napi(catch_unwind)]
    pub async fn take_advertisement(&self) -> Result<Option<AdvertisementInfo>> {
        Ok(self
            .central
            .take_advertisement()
            .await
            .map(|snapshot| advertisement_info(&snapshot)))
    }

    /// OS-adapter failure counts since process start (all centrals).
    #[napi(catch_unwind)]
    pub fn os_adapter_failures() -> Result<OsAdapterFailuresInfo> {
        const OP: &str = "dispatch.os-adapter-failures";
        let failures = ubm_desktop::btleplug_backend::os_adapter_failures();
        Ok(OsAdapterFailuresInfo {
            link_state_release: number_wire(failures.link_state_release, OP).map_err(to_napi)?,
            event_drops: number_wire(failures.event_drops, OP).map_err(to_napi)?,
            watch_failures: number_wire(failures.watch_failures, OP).map_err(to_napi)?,
            advertisement_read_failures: number_wire(failures.advertisement_read_failures, OP)
                .map_err(to_napi)?,
        })
    }

    /// Take one observation of the live scan with its scan id and age
    /// (`null` when none is waiting). The core queues only while a scan is
    /// live and clears the queue when one starts or stops (finding 121).
    #[napi(catch_unwind)]
    pub async fn take_scan_observation(&self) -> Result<Option<ScanObservationInfo>> {
        Ok(self
            .central
            .take_scan_observation()
            .await
            .map(|observation| ScanObservationInfo {
                advertisement: advertisement_info(&observation.snapshot),
                scan_operation_id: observation.scan_operation_id.as_str().to_owned(),
                age_ms: observation.age.as_secs_f64() * 1000.0,
            }))
    }

    /// Observations evicted past the queue cap (loss is counted, never
    /// silent).
    #[napi(catch_unwind)]
    pub fn advertisement_overflow_count(&self) -> Result<i64> {
        number_wire(
            self.central.advertisement_overflow_count(),
            "dispatch.advertisement-overflow",
        )
        .map_err(to_napi)
    }

    /// Explicit host wake/start hook. Runs native continuation on the existing
    /// central; no renderer callback is needed for collection or recovery.
    #[napi(catch_unwind)]
    pub async fn continuation_execute(
        &self,
        peer_id: String,
        declaration: String,
    ) -> Result<String> {
        let result = self
            .continuation
            .engine
            .execute(&peer_id, &declaration)
            .await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    #[napi(catch_unwind)]
    pub async fn continuation_prepare_claim(
        &self,
        max_items: u32,
        max_bytes: u32,
    ) -> Result<String> {
        let result = self
            .continuation
            .engine
            .prepare_claim(max_items, max_bytes)
            .await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    /// Established retained-prefix V1 operation. It remains a distinct
    /// method from V2 so an older bridge can neither request nor decode a
    /// richer continuation claim.
    #[napi(catch_unwind)]
    pub async fn continuation_prepare_retained_claim_v1(
        &self,
        max_items: u32,
        max_bytes: u32,
    ) -> Result<String> {
        let result = self
            .continuation
            .engine
            .prepare_claim_versioned(
                ubm_desktop::continuation::CONTINUATION_HANDOFF_V1,
                max_items,
                max_bytes,
            )
            .await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    /// Explicit retained-prefix V2 negotiation. The caller must also use
    /// the V2 notification recovery transport; V1 never receives V2
    /// descriptor records.
    #[napi(catch_unwind)]
    pub async fn continuation_prepare_retained_claim_v2(
        &self,
        max_items: u32,
        max_bytes: u32,
    ) -> Result<String> {
        let result = self
            .continuation
            .engine
            .prepare_claim_versioned(
                ubm_desktop::continuation::CONTINUATION_HANDOFF_V2,
                max_items,
                max_bytes,
            )
            .await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    #[napi(catch_unwind)]
    pub async fn continuation_acknowledge_claim(&self, token: String) -> Result<String> {
        let result = self.continuation.engine.acknowledge_claim(&token).await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    #[napi(catch_unwind)]
    pub async fn continuation_acknowledge_retained_claim_v1(
        &self,
        token: String,
    ) -> Result<String> {
        let result = self.continuation.engine.acknowledge_claim_v1(&token).await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    /// Retires an acknowledged V1 retained-prefix receipt.  This remains a
    /// separate bridge operation so the receipt owner is not implicitly
    /// released when acknowledgement is retried after a lost response.
    #[napi(catch_unwind)]
    pub async fn continuation_retire_retained_claim_receipt_v1(
        &self,
        token: String,
    ) -> Result<String> {
        let result = self
            .continuation
            .engine
            .retire_claim_receipt_v1(&token)
            .await
            .map(|()| serde_json::json!({}));
        Ok(ubm_desktop::continuation::envelope(result))
    }

    #[napi(catch_unwind)]
    pub async fn continuation_acknowledge_retained_claim_v2(
        &self,
        token: String,
    ) -> Result<String> {
        let result = self.continuation.engine.acknowledge_claim_v2(&token).await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    #[napi(catch_unwind)]
    pub async fn continuation_describe_backlog(&self) -> Result<String> {
        let result = self.continuation.engine.describe_backlog().await;
        Ok(ubm_desktop::continuation::envelope(result))
    }

    /// Trusted Node/main-process path only; never expose this method over IPC.
    #[napi(catch_unwind)]
    pub fn continuation_recording_store(&self) -> crate::recording::ContinuationRecordingStore {
        crate::recording::ContinuationRecordingStore::from_engine(self.continuation.engine.clone())
    }

    /// Bind an already-open, host-authorized recording to retained peer-source
    /// failure recovery. The caller supplies only the registry recording id;
    /// filesystem paths and implicit journal creation never cross this route.
    #[napi(catch_unwind)]
    pub async fn attach_peer_failure_recovery_recording(&self, id: String) -> Result<()> {
        let registry = self.continuation.engine.recording_registry();
        let journal = ubm_desktop::continuation_journal::run_blocking_result(move || {
            registry
                .get(&id)
                .map_err(ubm_desktop::continuation::recording_failure)
        })
        .await
        .map_err(|error| Error::from_reason(error.to_string()))?;
        let ledger = ubm_desktop::continuation_journal::run_blocking_result(move || {
            journal
                .peer_failure_recovery_ledger()
                .map_err(ubm_desktop::continuation::recording_failure)
        })
        .await
        .map_err(|error| Error::from_reason(error.to_string()))?;
        self.central
            .attach_peer_failure_recovery_ledger(ledger)
            .await
            .map_err(fail)
    }

    /// Trusted Node/main-process retry for offers retained after a transient
    /// durable-stage refusal. It is intentionally not forwarded over IPC.
    #[napi(catch_unwind)]
    pub async fn retry_peer_failure_recovery_staging(&self) -> Result<u32> {
        let staged = self
            .central
            .retry_pending_peer_failure_recoveries()
            .await
            .map_err(fail)?;
        u32::try_from(staged).map_err(|_| Error::from_reason("peer failure retry count overflow"))
    }

    /// Enumerate durable recipient handles restored from the host-attached
    /// recording. This is trusted main-process data: it exposes the original
    /// opaque lease and provenance, never a substituted live subscription.
    #[napi(catch_unwind)]
    pub fn list_peer_notification_failure_recoveries(
        &self,
    ) -> Vec<DurablePeerSourceFailureRecoveryHandleInfo> {
        self.central
            .durable_peer_failure_recoveries()
            .into_iter()
            .flat_map(|occurrence| {
                let producer_ack = match occurrence.producer_ack {
                    ubm_desktop::central::DurablePeerFailureProducerAck::NotStarted => {
                        "not-started"
                    }
                    ubm_desktop::central::DurablePeerFailureProducerAck::InFlight => "in-flight",
                    ubm_desktop::central::DurablePeerFailureProducerAck::Committed => "committed",
                }
                .to_owned();
                occurrence.recipients.into_iter().map(move |recipient| {
                    let mut descriptor = peer_source_failure_descriptor_info(occurrence.descriptor);
                    descriptor.recipient_lease = Some(recipient.recipient_lease.clone());
                    DurablePeerSourceFailureRecoveryHandleInfo {
                        descriptor,
                        peer_id: recipient.scope.0,
                        service_uuid: recipient.scope.1,
                        service_occurrence: recipient.scope.2.to_string(),
                        characteristic_uuid: recipient.scope.3,
                        characteristic_occurrence: recipient.scope.4.to_string(),
                        consumer: recipient.consumer,
                        recipient_lease: recipient.recipient_lease,
                        contiguous_read: recipient.contiguous_read.to_string(),
                        acknowledged: recipient.acknowledged,
                        producer_ack: producer_ack.clone(),
                    }
                })
            })
            .collect()
    }

    #[napi(catch_unwind)]
    pub async fn continuation_configure_recording_directory(
        &self,
        directory: String,
    ) -> Result<String> {
        let engine = self.continuation.engine.clone();
        let result = ubm_desktop::continuation_journal::run_blocking(move || {
            engine.configure_recording_directory(std::path::Path::new(&directory))
        })
        .await;
        Ok(ubm_desktop::continuation::envelope(result))
    }
    #[napi(catch_unwind)]
    pub async fn continuation_recording_status(&self, id: String) -> Result<String> {
        let engine = self.continuation.engine.clone();
        Ok(ubm_desktop::continuation::envelope(
            ubm_desktop::continuation_journal::run_blocking(move || engine.recording_status(&id))
                .await,
        ))
    }
    #[napi(catch_unwind)]
    pub async fn continuation_recording_prepare(
        &self,
        id: String,
        max_items: u32,
        max_bytes: u32,
    ) -> Result<String> {
        let engine = self.continuation.engine.clone();
        Ok(ubm_desktop::continuation::envelope(
            ubm_desktop::continuation_journal::run_blocking(move || {
                engine.recording_prepare(&id, max_items, max_bytes)
            })
            .await,
        ))
    }
    #[napi(catch_unwind)]
    pub async fn continuation_recording_acknowledge(
        &self,
        id: String,
        token: String,
    ) -> Result<String> {
        let engine = self.continuation.engine.clone();
        Ok(ubm_desktop::continuation::envelope(
            ubm_desktop::continuation_journal::run_blocking(move || {
                engine.recording_acknowledge(&id, &token)
            })
            .await,
        ))
    }
    #[napi(catch_unwind)]
    pub async fn continuation_recording_stop(&self, id: String) -> Result<String> {
        let engine = self.continuation.engine.clone();
        Ok(ubm_desktop::continuation::envelope(
            ubm_desktop::continuation_journal::run_blocking(move || engine.recording_stop(&id))
                .await,
        ))
    }
    #[napi(catch_unwind)]
    pub async fn continuation_recording_clear(&self, id: String) -> Result<String> {
        let engine = self.continuation.engine.clone();
        Ok(ubm_desktop::continuation::envelope(
            ubm_desktop::continuation_journal::run_blocking(move || engine.recording_clear(&id))
                .await,
        ))
    }

    /// Connect to a known peer.
    #[napi(catch_unwind)]
    pub async fn connect(&self, options: ConnectOptions) -> Result<ConnectionInfo> {
        self.connect_intent(options, false).await
    }

    #[napi(catch_unwind)]
    pub async fn connect_when_available(&self, options: ConnectOptions) -> Result<ConnectionInfo> {
        self.connect_intent(options, true).await
    }

    async fn connect_intent(
        &self,
        options: ConnectOptions,
        deferred: bool,
    ) -> Result<ConnectionInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.connect",
            )
            .map_err(to_napi)?;
        bump(&self.counters.connect);
        let handle = if deferred {
            self.central
                .connect_when_available(&options.peer_id, &options.lease, ctl)
                .await
        } else {
            self.central
                .connect(&options.peer_id, &options.lease, ctl)
                .await
        }
        .map_err(fail)?;
        Ok(ConnectionInfo {
            peer_key: handle.peer_key,
            connection_generation: handle.connection_generation,
        })
    }

    /// Release this caller's connection lease. `"released"` confirms that
    /// lease's release, not physical disconnection when another owner remains.
    #[napi(catch_unwind)]
    pub async fn retain_connection_lease(
        &self,
        options: RetainConnectionLeaseOptions,
    ) -> Result<()> {
        self.central
            .retain_connection_lease(
                &options.peer_id,
                &options.source_lease,
                &options.destination_lease,
                &options.connection_generation,
            )
            .await
            .map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn disconnect(&self, options: LeaseOptions) -> Result<ConnectionReleaseInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.disconnect",
            )
            .map_err(to_napi)?;
        bump(&self.counters.disconnect);
        self.central
            .release_connection_lease_report(&options.peer_id, &options.lease, ctl)
            .await
            .map(|report| ConnectionReleaseInfo {
                schema: "ubm-desktop-release/1".to_owned(),
                state: "released".to_owned(),
                peer_id: options.peer_id,
                lease: options.lease,
                connection_generation: report.connection_generation,
                platform: report.platform.as_ref().map(platform_wire),
            })
            .map_err(fail)
    }

    /// RSSI of the live link, in dBm, measured by the OS for this lease.
    #[napi(catch_unwind)]
    pub async fn read_rssi(&self, options: LeaseOptions) -> Result<i32> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.read-rssi",
            )
            .map_err(to_napi)?;
        bump(&self.counters.read_rssi);
        self.central
            .read_rssi(&options.peer_id, &options.lease, ctl)
            .await
            .map(i32::from)
            .map_err(fail)
    }

    /// Effective ATT MTU of the live link when the OS observed one.
    /// Windows reads `GattSession.MaxPduSize`. Linux reads the BlueZ
    /// characteristic MTU. macOS returns null: CoreBluetooth's write
    /// length is not an ATT MTU. Null is unobserved, not a link failure.
    #[napi(catch_unwind)]
    pub async fn read_effective_mtu(&self, options: LeaseOptions) -> Result<Option<i32>> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.read-effective-mtu",
            )
            .map_err(to_napi)?;
        bump(&self.counters.read_effective_mtu);
        self.central
            .read_effective_mtu(&options.peer_id, &options.lease, ctl)
            .await
            .map(|mtu| mtu.map(i32::from))
            .map_err(fail)
    }

    /// Discover the peer database; returns the registration report.
    #[napi(catch_unwind)]
    pub async fn discover(&self, options: LeaseOptions) -> Result<DiscoveryInfo> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.discover",
            )
            .map_err(to_napi)?;
        bump(&self.counters.discover);
        let report = self
            .central
            .discover(&options.peer_id, &options.lease, ctl)
            .await
            .map_err(fail)?;
        let paths_registered =
            count_wire(report.paths_registered as u64, "dispatch.discover").map_err(to_napi)?;
        Ok(DiscoveryInfo {
            paths_registered,
            connection_generation: report.connection_generation,
            database_generation: report.database_generation,
        })
    }

    /// Read the peer's current discovery tree in registration order.
    #[napi(catch_unwind)]
    pub async fn discovered_paths(&self, peer_id: String) -> Result<Vec<PathInfo>> {
        let paths = self
            .central
            .discovered_paths(&peer_id)
            .await
            .map_err(fail)?;
        paths
            .iter()
            .map(|path| path_info(path, "dispatch.discovered-paths"))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(to_napi)
    }

    /// GATT read through a validated path, with the radio's provenance.
    #[napi(catch_unwind)]
    pub async fn read(&self, options: ReadOptions) -> Result<ReadInfo> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.read",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        bump(&self.counters.read);
        let read = self
            .central
            .read(&options.peer_id, &selector, ctl)
            .await
            .map_err(fail)?;
        Ok(ReadInfo {
            value: Buffer::from(read.value),
            provenance: read.provenance.as_str().to_owned(),
        })
    }

    /// Admit and copy a GATT write synchronously before starting its worker.
    #[napi(js_name = "write", catch_unwind)]
    pub fn write_owned(&self, env: Env, options: WriteOptions) -> Result<JsObject> {
        env.execute_tokio_future(self.prepare_write(options, false)?, |_, ()| Ok(()))
    }

    /// Native-owned readiness wait, payload and queue position.
    #[napi(catch_unwind)]
    pub fn write_when_ready(&self, env: Env, options: WriteOptions) -> Result<JsObject> {
        env.execute_tokio_future(self.prepare_write(options, true)?, |_, ()| Ok(()))
    }

    #[napi(catch_unwind)]
    pub fn acquire_gatt(&self, env: Env, options: ReadOptions, kind: String) -> Result<JsObject> {
        let kind = match kind.as_str() {
            "write" => ubm_desktop::acquired_gatt::AcquisitionKind::Write,
            "notify" => ubm_desktop::acquired_gatt::AcquisitionKind::Notify,
            _ => {
                return Err(fail(DesktopError::new(
                    BleErrorCode::ArgumentInvalid,
                    BleErrorDomain::Gatt,
                    "dispatch.acquire-gatt.kind",
                )));
            }
        };
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.acquire-gatt",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        let ctl = self
            .central
            .bind_gatt_admission(&options.peer_id, ctl)
            .map_err(fail)?;
        let central = self.central.clone();
        env.execute_tokio_future(
            async move {
                central
                    .acquire_gatt(&options.peer_id, &selector, kind, ctl)
                    .await
                    .map(|handle| AcquiredInfo {
                        handle: handle.handle,
                        mtu: u32::from(handle.mtu),
                    })
                    .map_err(fail)
            },
            |_, value| Ok(value),
        )
    }

    #[napi(catch_unwind)]
    pub fn acquired_write(&self, env: Env, options: AcquiredWriteOptions) -> Result<JsObject> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.acquired-write",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        let ctl = self
            .central
            .bind_gatt_admission(&options.peer_id, ctl)
            .map_err(fail)?;
        let value = options.value.as_ref().to_vec();
        let central = self.central.clone();
        env.execute_tokio_future(
            async move {
                central
                    .acquired_write(&options.handle, value, ctl)
                    .await
                    .map_err(fail)
            },
            |_, ()| Ok(()),
        )
    }

    #[napi(catch_unwind)]
    pub async fn acquired_receive(&self, options: AcquiredOptions) -> Result<Buffer> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.acquired-receive",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        self.central
            .acquired_receive(&options.handle, ctl)
            .await
            .map(Buffer::from)
            .map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn close_acquired(&self, options: AcquiredOptions) -> Result<()> {
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.acquired-close",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        self.central
            .close_acquired(&options.handle, ctl)
            .await
            .map_err(fail)
    }

    /// GATT descriptor read through a validated path.
    #[napi(catch_unwind)]
    pub async fn read_descriptor(&self, options: ReadOptions) -> Result<Buffer> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.read-descriptor",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        bump(&self.counters.read_descriptor);
        let value = self
            .central
            .read_descriptor(&options.peer_id, &selector, ctl)
            .await
            .map_err(fail)?;
        Ok(Buffer::from(value))
    }

    /// GATT descriptor write through a validated path.
    #[napi(catch_unwind)]
    pub async fn write_descriptor(&self, options: WriteDescriptorOptions) -> Result<()> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.write-descriptor",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        bump(&self.counters.write_descriptor);
        self.central
            .write_descriptor(
                &options.peer_id,
                &selector,
                options.value.as_ref().to_vec(),
                ctl,
            )
            .await
            .map_err(fail)
    }

    /// Ordered-group wire versions supported by this native binding.
    #[napi(catch_unwind)]
    pub fn ordered_group_wire_version(&self) -> u32 {
        5
    }

    #[napi(catch_unwind)]
    pub fn ordered_capacity_wire_version(&self) -> u32 {
        1
    }

    /// Increase the budget of the exact retained collection and source generation.
    #[napi(catch_unwind)]
    pub async fn increase_ordered_byte_capacity(
        &self,
        options: OrderedCapacityOptions,
    ) -> Result<OrderedCapacityResult> {
        if options.wire_version != 1 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered.capacity.version",
                "ordered capacity wire version must be 1",
            )));
        }
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.increase-capacity")
            .map_err(to_napi)?;
        let generation = match options.source_generation.kind.as_str() {
            "counter" => ubm_core::ordered_notifications::SourceGeneration::Counter(
                ordered_u64(
                    &options.source_generation.value,
                    "dispatch.ordered.increase-capacity",
                )
                .map_err(to_napi)?,
            ),
            "opaque" if !options.source_generation.value.is_empty() => {
                ubm_core::ordered_notifications::SourceGeneration::Opaque(
                    options.source_generation.value,
                )
            }
            _ => {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Gatt.as_str(),
                    "dispatch.ordered.increase-capacity",
                    "invalid source generation",
                )));
            }
        };
        let previous = self
            .central
            .increase_ordered_batch_byte_capacity(
                &options.peer_id,
                id,
                &generation,
                options.max_bytes as usize,
            )
            .await
            .map_err(fail)?;
        Ok(OrderedCapacityResult {
            previous_max_bytes: previous as u32,
            max_bytes: options.max_bytes,
            maximum_max_bytes: ubm_core::contracts::MAX_STREAM_BYTE_CAPACITY as u32,
        })
    }

    /// Exact metadata revision required before opening ordered sources.
    #[napi(catch_unwind)]
    pub fn ordered_metadata_version(&self) -> u32 {
        2
    }

    /// Receipt schema emitted by this central's ordered recording owner.
    #[napi(catch_unwind)]
    pub fn ordered_recording_receipt_version(&self) -> u32 {
        crate::recording::ordered_recording_receipt_version()
    }

    /// Reserve an opaque group identity before asynchronous setup begins.
    #[napi(catch_unwind)]
    pub fn reserve_ordered_group(&self, peer_id: String) -> Result<String> {
        self.central
            .reserve_ordered_batch(&peer_id)
            .map(|id| id.to_string())
            .map_err(fail)
    }

    /// Install one ordered source before enabling its members.
    #[napi(catch_unwind)]
    pub async fn open_ordered_group(&self, options: OrderedOpenOptions) -> Result<()> {
        if options.wire_version != 5 || options.metadata_version != Some(2) {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered.version",
                "ordered group wire version must be 5 and metadata version must be 2",
            )));
        }
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.open").map_err(to_napi)?;
        let mut requests = Vec::with_capacity(options.members.len());
        for member in &options.members {
            let member_id =
                ordered_u64(&member.member_id, "dispatch.ordered.member").map_err(to_napi)?;
            requests.push(ubm_desktop::central::OrderedClaimRequest {
                member_id,
                selector: selector_of(&member.selector).map_err(to_napi)?,
                consumer: format!("ordered-{id}-{member_id}"),
                delivery: delivery_mode(member.delivery_mode.as_deref()).map_err(to_napi)?,
                preference: delivery_mode(member.preferred_delivery_mode.as_deref())
                    .map_err(to_napi)?,
            });
        }
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.ordered.open",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease);
        self.central
            .open_reserved_ordered_batch(
                &options.peer_id,
                id,
                &options.connection_generation,
                &options.database_generation,
                &requests,
                options.max_items as usize,
                options.max_bytes as usize,
                options.max_controls as usize,
                ctl,
            )
            .await
            .map_err(fail)
    }

    /// Reserve a session-owned replay handle before native recording effects.
    #[napi(catch_unwind)]
    pub fn reserve_ordered_recording_start(&self) -> Result<String> {
        if self.process_closing.load(Ordering::SeqCst) {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::LifecycleDestroyed.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-recording.start",
                "process host is closing",
            )));
        }
        let mut slots = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?;
        if slots.len() >= 256 {
            return Err(Error::from_reason("recording start capacity reached"));
        }
        let id = self
            .next_ordered_recording_start
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .map_err(|_| Error::from_reason("recording start identity exhausted"))?;
        slots.insert(
            id,
            Arc::new(AsyncMutex::new(OrderedRecordingStartSlot::default())),
        );
        Ok(id.to_string())
    }

    /// Start is retained in a detached worker; repeated exact requests replay its receipt.
    #[napi(catch_unwind)]
    pub async fn start_ordered_recording(
        &self,
        options: OrderedRecordingStartOptions,
    ) -> Result<String> {
        let admission = self.recording_start_gate.lock().await;
        if options.wire_version != 5 || options.metadata_version != Some(2) {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-recording.version",
                "ordered group wire version must be 5 and metadata version must be 2",
            )));
        }
        let handle = ordered_u64(&options.start_handle, "dispatch.ordered-recording.start")
            .map_err(to_napi)?;
        let slot = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .get(&handle)
            .cloned()
            .ok_or_else(|| Error::from_reason("unknown recording start handle"))?;
        let mut members = Vec::with_capacity(options.members.len());
        for member in &options.members {
            members.push(ubm_desktop::ordered_recording::OrderedRecordingMember {
                member_id: ordered_u64(&member.member_id, "dispatch.ordered-recording.member")
                    .map_err(to_napi)?,
                public_member_id: member.public_member_id.clone(),
                selector: selector_of(&member.selector).map_err(to_napi)?,
                delivery: delivery_mode(member.delivery_mode.as_deref()).map_err(to_napi)?,
                preference: delivery_mode(member.preferred_delivery_mode.as_deref())
                    .map_err(to_napi)?,
            });
        }
        let declaration = ubm_desktop::ordered_recording::OrderedRecordingDeclaration {
            peer_id: options.peer_id,
            connection_generation: options.connection_generation,
            database_generation: options.database_generation,
            members,
            max_items: options.max_items as usize,
            max_bytes: options.max_bytes as usize,
            max_controls: options.max_controls as usize,
        };
        let context = declaration
            .context()
            .map_err(|_| Error::from_reason("invalid ordered recording declaration"))?;
        let signature = serde_json::json!({"declaration":context,"recordingId":options.recording_id,"maxBytes":options.recording_max_bytes,"maxRecords":options.recording_max_records,"lease":options.lease}).to_string();
        let central = Arc::new(self.central.clone());
        let registry = self.continuation.engine.recording_registry();
        let id = options.recording_id;
        let original_lease = options.lease.clone();
        let quota = ubm_desktop::continuation_journal::JournalQuota {
            max_bytes: u64::from(options.recording_max_bytes),
            max_records: u64::from(options.recording_max_records),
        };
        let control = {
            let mut state = slot.lock().await;
            if state.retired {
                return Err(Error::from_reason("recording start handle retired"));
            }
            if state.worker_failed {
                return Err(Error::from_reason(
                    "recording start worker failed; owner retained for cleanup",
                ));
            }
            if let Some(existing) = &state.signature {
                if existing != &signature {
                    return Err(Error::from_reason("recording start handle request differs"));
                }
                if let Some(result) = &state.result {
                    return Ok(result.clone());
                }
                return Err(Error::from_reason("recording start result unresolved"));
            }
            if self.process_closing.load(Ordering::SeqCst) {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::LifecycleDestroyed.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.ordered-recording.start",
                    "process host is closing",
                )));
            }
            let control = self
                .control(
                    options.timeout_ms,
                    options.ticket.as_deref(),
                    "dispatch.ordered-recording.start",
                )
                .map_err(to_napi)?
                .with_connection_lease(options.lease);
            state.signature = Some(signature);
            state.launch_pending = true;
            control
        };
        #[cfg(test)]
        let panic_phase = self.ordered_recording_start_panic.swap(0, Ordering::SeqCst);
        let sessions = Arc::clone(&self.recording_reclaim_sessions);
        let supervisor = tokio::spawn(async move {
            let worker_slot = Arc::clone(&slot);
            let worker = tokio::spawn(async move {
                let mut state = worker_slot.lock().await;
                let recording_id = id.clone();
                #[cfg(test)]
                if panic_phase == 1 {
                    panic!("synthetic start worker before owner");
                }
                let result = match ubm_desktop::ordered_recording::OrderedRecording::prepare(central, registry, id, quota, declaration).await {
                Err(error) => {
                    serde_json::json!({"kind":"prepare-failed","receipt":ubm_desktop::ordered_recording::prepare_failure_receipt(&recording_id, &error)}).to_string()
                },
                Ok(owner) => {
                    state.owner = Some(Arc::clone(&owner));
                    #[cfg(test)]
                    if panic_phase == 2 { panic!("synthetic start worker after owner"); }
                    match owner.issue_recovery_capability() {
                        Err(error) => ubm_desktop::ordered_recording::owner_failure_receipt(owner.recording_id(), owner.collection_id(), &error).to_string(),
                        Ok(capability) => {
                            state.recovery_capability = Some(capability);
                            match owner.start_receipt(control).await {
                                Ok(receipt) => {
                                    if receipt["state"] == "active" {
                                        match sessions.lock() {
                                            Ok(mut bindings) => {
                                                bindings.retain(|(recording, _)| recording != &recording_id);
                                                bindings.insert((recording_id.clone(), original_lease));
                                                serde_json::json!({"kind":"started","receipt":receipt}).to_string()
                                            },
                                            Err(_) => {
                                                let error = ubm_desktop::ordered_recording::RecordingError::Source(DesktopError::new(BleErrorCode::LifecycleInvalidState, BleErrorDomain::Cleanup, "dispatch.ordered-recording.session").with_detail("recording session registry interrupted"));
                                                ubm_desktop::ordered_recording::owner_failure_receipt(owner.recording_id(), owner.collection_id(), &error).to_string()
                                            }
                                        }
                                    } else {
                                        serde_json::json!({"kind":"started","receipt":receipt}).to_string()
                                    }
                                },
                                Err(error) => ubm_desktop::ordered_recording::owner_failure_receipt(owner.recording_id(), owner.collection_id(), &error).to_string(),
                            }
                        }
                    }
                }
            };
                state.result = Some(result.clone());
                state.launch_pending = false;
                Ok(result)
            });
            match worker.await {
                Ok(result) => result,
                Err(_) => {
                    let mut state = slot.lock().await;
                    state.worker_failed = true;
                    state.launch_pending = false;
                    Err(Error::from_reason("recording start worker interrupted"))
                }
            }
        });
        drop(admission);
        supervisor
            .await
            .map_err(|_| Error::from_reason("recording start supervisor interrupted"))?
    }

    #[napi(catch_unwind)]
    pub fn ordered_recording_start_status(&self, start_handle: String) -> Result<String> {
        let handle =
            ordered_u64(&start_handle, "dispatch.ordered-recording.status").map_err(to_napi)?;
        let slot = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .get(&handle)
            .cloned();
        let Some(slot) = slot else {
            let issued =
                handle > 0 && handle < self.next_ordered_recording_start.load(Ordering::SeqCst);
            return Ok(
                serde_json::json!({"state":if issued { "retired" } else { "unknown" }}).to_string(),
            );
        };
        let outcome = match slot.try_lock() {
            Ok(state) => Ok(match &state.result { _ if state.worker_failed => serde_json::json!({"state":"failed","receipt":null}).to_string(), Some(result) => serde_json::json!({"state":"result","result":serde_json::from_str::<serde_json::Value>(result).map_err(|_| Error::from_reason("recording start receipt invalid"))?}).to_string(), None => serde_json::json!({"state":"pending"}).to_string() }),
            Err(_) => Ok(serde_json::json!({"state":"pending"}).to_string()),
        };
        outcome
    }

    /// Trusted process host only: issue the original owner's recovery secret
    /// while its authenticated start receipt is still retained.
    #[napi(catch_unwind)]
    pub async fn issue_ordered_recording_recovery(&self, start_handle: String) -> Result<String> {
        let handle =
            ordered_u64(&start_handle, "dispatch.ordered-recording.recovery").map_err(to_napi)?;
        let slot = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .get(&handle)
            .cloned()
            .ok_or_else(|| Error::from_reason("unknown recording start handle"))?;
        let state = slot.lock().await;
        let owner = state
            .owner
            .as_ref()
            .ok_or_else(|| Error::from_reason("recording owner unavailable"))?;
        let result = state
            .result
            .as_ref()
            .ok_or_else(|| Error::from_reason("recording start unresolved"))?;
        let parsed: serde_json::Value = serde_json::from_str(result)
            .map_err(|_| Error::from_reason("invalid recording start receipt"))?;
        if parsed["kind"] != "started" || parsed["receipt"]["state"] != "active" {
            return Err(Error::from_reason("recording start is not active"));
        }
        let capability = state
            .recovery_capability
            .as_ref()
            .ok_or_else(|| Error::from_reason("recording recovery capability unavailable"))?;
        Ok(serde_json::json!({"recordingId":owner.recording_id(),"peerId":owner.peer_id(),"collectionId":owner.collection_id().to_string(),"capability":capability}).to_string())
    }

    /// Trusted host bridge. The capability, lease and caller key are checked
    /// by the shared native reservation on every operation.
    #[napi(catch_unwind)]
    pub async fn ordered_recording_reclaim(
        &self,
        action: String,
        options: RecordingReclaimOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.recording-reclaim.version",
                "recording reclaim wire version must be 2",
            )));
        }
        let request_key = (
            options.recording_id.clone(),
            options.lease.clone(),
            options.caller_key.clone(),
        );
        if action == "next" {
            let _admission = self.recording_start_gate.lock().await;
            {
                let requests = self
                    .recording_reclaim_requests
                    .lock()
                    .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
                if let Some(receipt) = requests.get(&request_key) {
                    if receipt.capability != options.capability || receipt.forgotten {
                        return Err(Error::from_reason("reclaim request is not available"));
                    }
                    return Ok(receipt.id.to_string());
                }
            }
            let refuse = |error: DispatchError| {
                serde_json::json!({"state":"not-reserved","error":error.wire_message()}).to_string()
            };
            if self.process_closing.load(Ordering::SeqCst) {
                return Ok(refuse(DispatchError::new(
                    BleErrorCode::LifecycleDestroyed.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.recording-reclaim.next",
                    "process host is closing",
                )));
            }
            let owner = match recorder_reclaim_authority(self, &options).await {
                Ok(owner) => owner,
                Err(error) => {
                    return Ok(
                        serde_json::json!({"state":"not-reserved","error":error.reason})
                            .to_string(),
                    );
                }
            };
            let mut requests = self
                .recording_reclaim_requests
                .lock()
                .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
            if requests.len() >= 256 {
                return Ok(refuse(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Cleanup.as_str(),
                    "dispatch.recording-reclaim.next",
                    "reclaim request capacity reached",
                )));
            }
            let id = match owner.next_request_id(&options.capability) {
                Ok(id) => id,
                Err(error) => return Ok(refuse(DispatchError::from(error))),
            };
            if let Err(error) =
                owner.reserve(id, &options.capability, &options.lease, &options.caller_key)
            {
                return Ok(refuse(DispatchError::from(error)));
            }
            requests.insert(
                request_key,
                RecordingReclaimHostReceipt {
                    id,
                    capability: options.capability.clone(),
                    forgotten: false,
                },
            );
            return Ok(id.to_string());
        }
        let id = ordered_u64(
            options
                .request_id
                .as_deref()
                .ok_or_else(|| Error::from_reason("reclaim request ID required"))?,
            "dispatch.recording-reclaim.request",
        )
        .map_err(to_napi)?;
        {
            let requests = self
                .recording_reclaim_requests
                .lock()
                .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
            if !requests
                .get(&request_key)
                .is_some_and(|receipt| receipt.id == id && receipt.capability == options.capability)
            {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::OwnershipDenied.as_str(),
                    BleErrorDomain::Gatt.as_str(),
                    "dispatch.recording-reclaim.request",
                    "reclaim request is not owned",
                )));
            }
        }
        if action == "forget-retirement" {
            let requests = self
                .recording_reclaim_requests
                .lock()
                .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
            if requests.get(&request_key).is_some_and(|receipt| {
                receipt.id == id && receipt.capability == options.capability && receipt.forgotten
            }) {
                return Ok(serde_json::json!({"state":"forgotten"}).to_string());
            }
        }
        let owner = recorder_reclaim_authority(self, &options).await?;
        let cap = options.capability.as_str();
        let lease = options.lease.as_str();
        let key = options.caller_key.as_str();
        match action.as_str() {
            "reserve" => owner.reserve(id, cap, lease, key).map_err(fail)?,
            "start" => owner.start(id, cap, lease, key).map_err(fail)?,
            "status" => {}
            "commit" => {
                let sessions = Arc::clone(&self.recording_reclaim_sessions);
                let binding = (options.recording_id.clone(), options.lease.clone());
                owner
                    .commit(id, cap, lease, key, || {
                        let mut sessions = sessions.lock().map_err(|_| {
                            DesktopError::new(
                                BleErrorCode::LifecycleInvalidState,
                                BleErrorDomain::Cleanup,
                                "dispatch.recording-reclaim.commit",
                            )
                        })?;
                        sessions.retain(|(recording, _)| recording != &binding.0);
                        sessions.insert(binding);
                        Ok(())
                    })
                    .map_err(fail)?;
            }
            "cancel" => owner.cancel(id, cap, lease, key).map_err(fail)?,
            "release" => owner.release(id, cap, lease, key).map_err(fail)?,
            "retire" => {
                owner.retire(id, cap, lease, key).map_err(fail)?;
                return Ok(serde_json::json!({"state":"retired"}).to_string());
            }
            "ack-retirement" => {
                owner
                    .acknowledge_retirement(id, cap, lease, key)
                    .map_err(fail)?;
                return Ok(serde_json::json!({"state":"acknowledged"}).to_string());
            }
            "forget-retirement" => {
                let mut requests = self
                    .recording_reclaim_requests
                    .lock()
                    .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
                let receipt = requests
                    .get_mut(&request_key)
                    .filter(|receipt| receipt.id == id && receipt.capability == options.capability)
                    .ok_or_else(|| Error::from_reason("reclaim request receipt unavailable"))?;
                owner.forget_retirement(id, cap, lease, key).map_err(fail)?;
                receipt.forgotten = true;
                return Ok(serde_json::json!({"state":"forgotten"}).to_string());
            }
            _ => return Err(Error::from_reason("unknown reclaim operation")),
        }
        Ok(reclaim_status_wire(
            owner.status(id, cap, lease, key).map_err(fail)?,
        ))
    }

    /// Synchronous trusted-process acknowledgement after JS observed the
    /// forgotten receipt. No native source operation occurs here.
    #[napi(catch_unwind)]
    pub fn confirm_ordered_recording_reclaim(
        &self,
        options: RecordingReclaimOptions,
    ) -> Result<()> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.recording-reclaim.version",
                "recording reclaim wire version must be 2",
            )));
        }
        let id = ordered_u64(
            options
                .request_id
                .as_deref()
                .ok_or_else(|| Error::from_reason("reclaim request ID required"))?,
            "dispatch.recording-reclaim.confirm",
        )
        .map_err(to_napi)?;
        let key = (options.recording_id, options.lease, options.caller_key);
        let mut requests = self
            .recording_reclaim_requests
            .lock()
            .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?;
        if !requests.get(&key).is_some_and(|receipt| {
            receipt.id == id && receipt.capability == options.capability && receipt.forgotten
        }) {
            return Err(Error::from_reason("reclaim forgotten receipt unavailable"));
        }
        requests.remove(&key);
        Ok(())
    }

    /// Forget a process session only after its supervisor has been removed.
    #[napi(catch_unwind)]
    pub fn forget_ordered_recording_session(&self, recording_id: String) -> Result<()> {
        let registry = self.continuation.engine.recording_registry();
        if self
            .recording_reclaim_requests
            .lock()
            .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?
            .keys()
            .any(|(recording, _, _)| recording == &recording_id)
        {
            return Err(Error::from_reason(
                "recording reclaim receipt remains retained",
            ));
        }
        if registry
            .ordered_owner(&recording_id, &self.central)
            .map_err(|_| Error::from_reason("recording owner lookup failed"))?
            .is_some()
        {
            return Err(Error::from_reason("recording owner still active"));
        }
        // Removing authorization is safe even if a panic left the set untrusted;
        // keep it poisoned so no subsequent operation can grant or use a lease.
        self.recording_reclaim_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(recording, _)| recording != &recording_id);
        Ok(())
    }

    #[napi(catch_unwind)]
    pub async fn retire_ordered_recording_start(&self, start_handle: String) -> Result<()> {
        let handle =
            ordered_u64(&start_handle, "dispatch.ordered-recording.retire").map_err(to_napi)?;
        let slot = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .get(&handle)
            .cloned();
        let Some(slot) = slot else {
            if handle > 0 && handle < self.next_ordered_recording_start.load(Ordering::SeqCst) {
                return Ok(());
            }
            return Err(Error::from_reason("unknown recording start handle"));
        };
        let mut state = slot.lock().await;
        if state.signature.is_some() && state.result.is_none() && !state.worker_failed {
            return Err(Error::from_reason("recording start is pending"));
        }
        if let Some(owner) = &state.owner {
            let status = owner.start_status();
            if matches!(status["state"].as_str(), Some("ready" | "failed")) {
                owner
                    .retire_start_receipt()
                    .await
                    .map_err(|_| Error::from_reason("recording receipt could not be retired"))?;
            }
        }
        state.retired = true;
        self.ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .remove(&handle);
        Ok(())
    }

    #[napi(catch_unwind)]
    pub fn ordered_marker_wire_version(&self) -> u32 {
        2
    }

    #[napi(catch_unwind)]
    pub fn ordered_marker_write_supported(&self) -> bool {
        self.central.boundary().ordered_marker_write_supported()
    }

    #[napi(catch_unwind)]
    pub fn ordered_recording_reclaim_supported(&self) -> bool {
        self.central
            .boundary()
            .ordered_recording_reclaim_supported()
    }

    #[napi(catch_unwind)]
    pub fn ordered_recording_reclaim_wire_version(&self) -> u32 {
        2
    }

    #[napi(catch_unwind)]
    pub async fn reserve_ordered_marker_write(
        &self,
        options: OrderedMarkerGroupOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-marker.version",
                "ordered marker wire version must be 2",
            )));
        }
        let collection = ordered_u64(&options.collection_id, "dispatch.ordered-marker.collection")
            .map_err(to_napi)?;
        let owner = self
            .central
            .marker_reservation_owner(&options.peer_id, collection, None)
            .await
            .map_err(fail)?;
        Ok(owner
            .reserve(&options.reservation_key)
            .await
            .map_err(fail)?
            .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn start_ordered_marker_write(
        &self,
        options: OrderedMarkerStartOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-marker.version",
                "ordered marker wire version must be 2",
            )));
        }
        let collection = ordered_u64(&options.collection_id, "dispatch.ordered-marker.collection")
            .map_err(to_napi)?;
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.ordered-marker.reservation",
        )
        .map_err(to_napi)?;
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let owner = self
            .central
            .marker_reservation_owner(&options.peer_id, collection, None)
            .await
            .map_err(fail)?;
        let status = owner
            .start(
                handle,
                selector,
                options.value.to_vec(),
                options.with_response,
            )
            .await
            .map_err(fail)?;
        Ok(
            ubm_desktop::ordered_wire::encode_marker_write_versioned(&status, 2)
                .ok_or_else(ordered_encoding_error)?
                .to_string(),
        )
    }
    #[napi(catch_unwind)]
    pub async fn ordered_marker_write_status(
        &self,
        options: OrderedMarkerReservationOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-marker.version",
                "ordered marker wire version must be 2",
            )));
        }
        let collection = ordered_u64(&options.collection_id, "dispatch.ordered-marker.collection")
            .map_err(to_napi)?;
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.ordered-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = self
            .central
            .marker_reservation_owner(&options.peer_id, collection, None)
            .await
            .map_err(fail)?;
        Ok(ubm_desktop::ordered_wire::encode_marker_write_versioned(
            &owner.status(handle).await.map_err(fail)?,
            2,
        )
        .ok_or_else(ordered_encoding_error)?
        .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn cancel_ordered_marker_write(
        &self,
        options: OrderedMarkerReservationOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-marker.version",
                "ordered marker wire version must be 2",
            )));
        }
        let collection = ordered_u64(&options.collection_id, "dispatch.ordered-marker.collection")
            .map_err(to_napi)?;
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.ordered-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = self
            .central
            .marker_reservation_owner(&options.peer_id, collection, None)
            .await
            .map_err(fail)?;
        Ok(ubm_desktop::ordered_wire::encode_marker_write_versioned(
            &owner.cancel(handle).await.map_err(fail)?,
            2,
        )
        .ok_or_else(ordered_encoding_error)?
        .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn forget_ordered_marker_write(
        &self,
        options: OrderedMarkerReservationOptions,
    ) -> Result<()> {
        if options.wire_version != 2 {
            return Err(to_napi(DispatchError::new(
                BleErrorCode::ProtocolIncompatible.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.ordered-marker.version",
                "ordered marker wire version must be 2",
            )));
        }
        let collection = ordered_u64(&options.collection_id, "dispatch.ordered-marker.collection")
            .map_err(to_napi)?;
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.ordered-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = self
            .central
            .marker_reservation_owner(&options.peer_id, collection, None)
            .await
            .map_err(fail)?;
        owner.forget(handle).await.map_err(fail)
    }

    #[napi(catch_unwind)]
    pub async fn reserve_recording_marker_write(
        &self,
        options: RecordingMarkerGroupOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(Error::from_reason("incompatible marker wire version"));
        }
        let owner = recorder_marker_authority(
            self,
            &options.recording_id,
            &options.peer_id,
            &options.lease,
        )
        .await?;
        Ok(owner
            .reserve(&options.reservation_key)
            .await
            .map_err(fail)?
            .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn start_recording_marker_write(
        &self,
        options: RecordingMarkerStartOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(Error::from_reason("incompatible marker wire version"));
        }
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.recording-marker.reservation",
        )
        .map_err(to_napi)?;
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let owner = recorder_marker_authority(
            self,
            &options.recording_id,
            &options.peer_id,
            &options.lease,
        )
        .await?;
        Ok(ubm_desktop::ordered_wire::encode_marker_write_versioned(
            &owner
                .start(
                    handle,
                    selector,
                    options.value.to_vec(),
                    options.with_response,
                )
                .await
                .map_err(fail)?,
            2,
        )
        .ok_or_else(ordered_encoding_error)?
        .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn recording_marker_write_status(
        &self,
        options: RecordingMarkerOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(Error::from_reason("incompatible marker wire version"));
        }
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.recording-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = recorder_marker_authority(
            self,
            &options.recording_id,
            &options.peer_id,
            &options.lease,
        )
        .await?;
        Ok(ubm_desktop::ordered_wire::encode_marker_write_versioned(
            &owner.status(handle).await.map_err(fail)?,
            2,
        )
        .ok_or_else(ordered_encoding_error)?
        .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn cancel_recording_marker_write(
        &self,
        options: RecordingMarkerOptions,
    ) -> Result<String> {
        if options.wire_version != 2 {
            return Err(Error::from_reason("incompatible marker wire version"));
        }
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.recording-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = recorder_marker_authority(
            self,
            &options.recording_id,
            &options.peer_id,
            &options.lease,
        )
        .await?;
        Ok(ubm_desktop::ordered_wire::encode_marker_write_versioned(
            &owner.cancel(handle).await.map_err(fail)?,
            2,
        )
        .ok_or_else(ordered_encoding_error)?
        .to_string())
    }
    #[napi(catch_unwind)]
    pub async fn forget_recording_marker_write(
        &self,
        options: RecordingMarkerOptions,
    ) -> Result<()> {
        if options.wire_version != 2 {
            return Err(Error::from_reason("incompatible marker wire version"));
        }
        let handle = ordered_u64(
            &options.reservation_id,
            "dispatch.recording-marker.reservation",
        )
        .map_err(to_napi)?;
        let owner = recorder_marker_authority(
            self,
            &options.recording_id,
            &options.peer_id,
            &options.lease,
        )
        .await?;
        owner.forget(handle).await.map_err(fail)
    }

    /// Poll exactly one native source record; wide integers stay decimal strings.
    #[napi(catch_unwind)]
    pub async fn poll_ordered_group(
        &self,
        options: OrderedGroupOptions,
    ) -> Result<OrderedDeliveryInfo> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.poll").map_err(to_napi)?;
        let delivery = self
            .central
            .poll_ordered_delivery(&options.peer_id, id)
            .await
            .map_err(fail)?;
        Ok(OrderedDeliveryInfo {
            delivery_id: delivery.delivery_id.map(|id| id.to_string()),
            record: ubm_desktop::ordered_wire::encode_versioned(delivery.poll, 2)
                .ok_or_else(ordered_encoding_error)?
                .to_string(),
        })
    }

    /// Acknowledge only a record already validated and retained by the caller.
    #[napi(catch_unwind)]
    pub async fn acknowledge_ordered_delivery(
        &self,
        options: OrderedDeliveryOptions,
    ) -> Result<()> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.delivery-ack")
            .map_err(to_napi)?;
        let delivery =
            ordered_u64(&options.delivery_id, "dispatch.ordered.delivery-ack").map_err(to_napi)?;
        self.central
            .acknowledge_ordered_delivery(&options.peer_id, id, delivery)
            .await
            .map_err(fail)
    }

    /// Settle a validated delivery identity using native typed discard evidence.
    #[napi(catch_unwind)]
    pub async fn discard_ordered_delivery(
        &self,
        options: OrderedDeliveryOptions,
    ) -> Result<OrderedDiscardInfo> {
        let id =
            ordered_u64(&options.collection_id, "dispatch.ordered.discard").map_err(to_napi)?;
        let delivery =
            ordered_u64(&options.delivery_id, "dispatch.ordered.discard").map_err(to_napi)?;
        self.central
            .discard_ordered_delivery(&options.peer_id, id, delivery)
            .await
            .map_err(fail)
            .and_then(ordered_discard_info)
    }

    /// Replay discard evidence until the caller acknowledges its exact receipt.
    #[napi(catch_unwind)]
    pub async fn poll_ordered_discard_receipt(
        &self,
        options: OrderedGroupOptions,
    ) -> Result<Option<OrderedDiscardInfo>> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.discard-poll")
            .map_err(to_napi)?;
        self.central
            .poll_ordered_discard_receipt(&options.peer_id, id)
            .await
            .map_err(fail)
            .and_then(|receipt| receipt.map(ordered_discard_info).transpose())
    }

    #[napi(catch_unwind)]
    pub async fn acknowledge_ordered_discard_receipt(
        &self,
        options: OrderedDeliveryOptions,
    ) -> Result<()> {
        let id =
            ordered_u64(&options.collection_id, "dispatch.ordered.discard-ack").map_err(to_napi)?;
        let receipt =
            ordered_u64(&options.delivery_id, "dispatch.ordered.discard-ack").map_err(to_napi)?;
        self.central
            .acknowledge_ordered_discard_receipt(&options.peer_id, id, receipt)
            .await
            .map_err(fail)
    }

    /// Inspect setup and cleanup without discarding any queued observation.
    #[napi(catch_unwind)]
    pub async fn ordered_group_status(&self, options: OrderedGroupOptions) -> Result<String> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.status").map_err(to_napi)?;
        let cleanup_complete = self
            .central
            .ordered_batch_cleanup_complete(&options.peer_id, id)
            .await
            .map_err(fail)?;
        let lease = self
            .central
            .ordered_batch_source_lease(&options.peer_id, id)
            .await
            .map_err(fail)?;
        let (setup_error, fence_error) = self
            .central
            .retained_ordered_batch_errors(&options.peer_id, id)
            .await
            .map_err(fail)?;
        let generation = lease.map(|lease| match lease.source_generation {
            ubm_core::ordered_notifications::SourceGeneration::Counter(value) => {
                serde_json::json!({"kind":"counter", "value":value.to_string()})
            }
            ubm_core::ordered_notifications::SourceGeneration::Opaque(value) => {
                serde_json::json!({"kind":"opaque", "value":value})
            }
        });
        let inventory = self
            .central
            .ordered_batch_member_status(&options.peer_id, id)
            .await
            .map_err(fail)?;
        let encode_failure = |error: DesktopError| {
            ubm_desktop::ordered_wire::failure_versioned(
                &ubm_desktop::ordered_notification_groups::failure_from_desktop(&error),
                2,
            )
            .ok_or_else(ordered_encoding_error)
        };
        let members: Vec<_> = inventory.into_iter().map(|member| {
            use ubm_desktop::central::OrderedMemberAcquisition;
            let acquisition = match member.acquisition {
                OrderedMemberAcquisition::NotStarted => "not-started",
                OrderedMemberAcquisition::Acquired => "acquired",
                OrderedMemberAcquisition::Indeterminate => "indeterminate",
            };
            let delivery = match member.effective_delivery {
                ObservedDelivery::Notification => "notification",
                ObservedDelivery::Indication => "indication",
                ObservedDelivery::Unknown => "unknown",
            };
            Ok(serde_json::json!({"memberId":member.member_id.to_string(), "acquisition":acquisition, "effectiveDelivery":delivery,
                "cleanupReleased":member.cleanup_released,
                "cleanupError":member.cleanup_error.map(&encode_failure).transpose()?}))
        }).collect::<Result<Vec<_>>>()?;
        let result = serde_json::json!({"sourceGeneration":generation, "members":members,
            "cleanupComplete":cleanup_complete,
            "setupError":setup_error.map(&encode_failure).transpose()?,
            "fenceError":fence_error.map(&encode_failure).transpose()?});
        let encoded = result.to_string();
        if encoded.len() > 1_048_576 {
            return Err(ordered_encoding_error());
        }
        Ok(encoded)
    }

    /// Retry exact cleanup. A pending FIFO must be drained before release.
    #[napi(catch_unwind)]
    pub async fn close_ordered_group(&self, options: OrderedGroupOptions) -> Result<String> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.close").map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.ordered.close",
            )
            .map_err(to_napi)?;
        let outcome = self
            .central
            .retry_retained_ordered_batch(&options.peer_id, id, ctl)
            .await
            .map_err(fail)?;
        Ok(match outcome {
            ubm_desktop::central::OrderedCleanupOutcome::Released => "released",
            ubm_desktop::central::OrderedCleanupOutcome::PendingSource => "pending-source",
            ubm_desktop::central::OrderedCleanupOutcome::PendingDrain => "pending-drain",
        }
        .to_owned())
    }

    /// Release the retained cleanup receipt after it has been copied by the caller.
    #[napi(catch_unwind)]
    pub async fn acknowledge_ordered_group(&self, options: OrderedGroupOptions) -> Result<()> {
        let id =
            ordered_u64(&options.collection_id, "dispatch.ordered.acknowledge").map_err(to_napi)?;
        self.central
            .acknowledge_ordered_batch(&options.peer_id, id)
            .await
            .map_err(fail)
    }

    /// Forget a previously acknowledged receipt; retrying an issued ID is safe.
    #[napi(catch_unwind)]
    pub async fn forget_ordered_group(&self, options: OrderedGroupOptions) -> Result<()> {
        let id = ordered_u64(&options.collection_id, "dispatch.ordered.forget").map_err(to_napi)?;
        self.central
            .forget_ordered_batch(&options.peer_id, id)
            .await
            .map_err(fail)
    }

    /// Subscribe one consumer; the physical CCCD enable is owned by Rust.
    /// Resolves with the delivery the radio reported.
    #[napi(catch_unwind)]
    pub async fn subscribe(&self, options: SubscribeOptions) -> Result<SubscribeInfo> {
        // Reserve/attach before CCCD enablement.  The source is not allowed
        // to activate if its terminal cannot be durably owned.
        let terminal_evidence = self
            .attach_terminal_evidence_scope(
                "subscription",
                options.terminal_evidence_scope.as_ref(),
                options.terminal_evidence_scope_utf16le.as_ref(),
                "dispatch.subscribe",
            )
            .map_err(to_napi)?;
        let terminal_evidence = self
            .configure_terminal_evidence(
                terminal_evidence,
                options.terminal_evidence_operation.as_deref(),
                "dispatch.subscribe",
            )
            .map_err(to_napi)?;
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let delivery = delivery_mode(options.delivery_mode.as_deref()).map_err(to_napi)?;
        let preference =
            delivery_mode(options.preferred_delivery_mode.as_deref()).map_err(to_napi)?;
        let policy = match options.overflow_policy.as_deref() {
            None => OverflowPolicy::Error,
            Some(name) => OverflowPolicy::from_str(name).ok_or_else(|| {
                to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.subscribe.overflow-policy",
                    format!("unknown overflow policy {name:?}"),
                ))
            })?,
        };
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.subscribe",
            )
            .map_err(to_napi)?
            .with_connection_lease(options.lease)
            .with_delivery_preference(preference);
        bump(&self.counters.subscribe);
        let observed: ObservedDelivery = self
            .central
            .subscribe_with_policy(
                &options.peer_id,
                &selector,
                &options.consumer,
                delivery,
                policy,
                ctl,
            )
            .await
            .map_err(fail)?;
        if let Some(binding) = terminal_evidence {
            self.subscription_terminal_evidence
                .lock()
                .map_err(|_| {
                    to_napi(DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Stream.as_str(),
                        "dispatch.subscribe",
                        "terminal evidence binding lock failed",
                    ))
                })?
                .insert(
                    Self::subscription_terminal_key(
                        &options.peer_id,
                        &options.selector,
                        &options.consumer,
                    ),
                    binding,
                );
        }
        Ok(SubscribeInfo {
            delivery: observed.as_str().to_owned(),
        })
    }

    /// Take one queued notification value (`null` when none is queued).
    /// `null` hides live-empty vs terminal vs closed; prefer
    /// [`UbmCentral::poll_notification`].
    #[napi(catch_unwind)]
    pub async fn take_notification(&self, options: SubscriptionOptions) -> Result<Option<Buffer>> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let value = self
            .central
            .take_notification(&options.peer_id, &selector, &options.consumer)
            .await
            .map_err(fail)?;
        if value.is_some() {
            bump(&self.counters.notification_values);
        }
        Ok(value.map(Buffer::from))
    }

    /// Notifications this central's radio intake dropped before any
    /// subscription could hold them (finding 131), cumulative. Each is also
    /// charged to its subscription under the consumer's overflow policy.
    #[napi(catch_unwind)]
    pub async fn ingress_notification_drops(&self) -> Result<i64> {
        number_wire(
            self.central
                .resource_counters()
                .await
                .ingress_notification_drops,
            "dispatch.ingress-notification-drops",
        )
        .map_err(to_napi)
    }

    #[napi(catch_unwind)]
    pub async fn resource_counters(&self) -> Result<ResourceCountersInfo> {
        const OP: &str = "dispatch.resource-counters";
        let counters = self.central.resource_counters().await;
        let count = |value: usize| {
            number_wire(
                u64::try_from(value).map_err(|_| to_napi(overflow_error(OP)))?,
                OP,
            )
            .map_err(to_napi)
        };
        Ok(ResourceCountersInfo {
            native_gatt_admissions: count(counters.native_gatt_admissions)?,
            acquired_gatt_transports: count(counters.acquired_gatt_transports)?,
            pending_gatt_acquisitions: count(counters.pending_gatt_acquisitions)?,
            routed_subscriptions: count(counters.routed_subscriptions)?,
            pending_disables: count(counters.pending_disables)?,
            retained_enablements: count(counters.retained_enablements)?,
            live_operations: count(counters.core.live_operations)?,
            live_connections: count(counters.core.live_connections)?,
            live_consumers: count(counters.core.live_consumers)?,
            scan_owned: counters.scan_owned,
        })
    }

    /// One consumer's cumulative stream accounting (`null` when the core
    /// holds no record for it): drops, replacements and upstream loss the
    /// host surfaces under the consumer's own overflow policy (finding 131).
    #[napi(catch_unwind)]
    pub async fn consumer_counters(
        &self,
        options: SubscriptionOptions,
    ) -> Result<Option<ConsumerCountersInfo>> {
        const OP: &str = "dispatch.consumer-counters";
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let accounting = self
            .central
            .consumer_counters(&options.peer_id, &selector, &options.consumer)
            .await
            .map_err(fail)?;
        accounting
            .map(|counts| {
                Ok(ConsumerCountersInfo {
                    dropped_items: number_wire(counts.dropped_oldest(), OP)?,
                    dropped_bytes: number_wire(counts.dropped_bytes(), OP)?,
                    replaced_items: number_wire(counts.replaced(), OP)?,
                    upstream_lost: number_wire(counts.upstream_lost(), OP)?,
                    terminated: counts.terminated(),
                })
            })
            .transpose()
            .map_err(to_napi)
    }

    /// Poll one consumer's stream with a typed outcome (F17).
    #[napi(catch_unwind)]
    pub async fn poll_notification(
        &self,
        options: SubscriptionOptions,
    ) -> Result<NotificationPollInfo> {
        const OP: &str = "dispatch.poll-notification";
        let terminal_key =
            Self::subscription_terminal_key(&options.peer_id, &options.selector, &options.consumer);
        if let Some(pending) = self
            .pending_subscription_terminals
            .lock()
            .map_err(|_| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "subscription terminal lock failed",
                ))
            })?
            .get(&terminal_key)
            .cloned()
        {
            if let Some(error) = pending.source_error {
                return Err(fail(error));
            }
            return Ok(NotificationPollInfo {
                kind: "terminal".to_owned(),
                value: None,
                receipt: None,
                provenance: None,
                source_generation: None,
                source_ordinal: None,
                cause: Some(pending.reason),
                peer_id: None,
                generation: None,
                skipped_records: None,
                dropped_items: Some(pending.dropped_items),
                dropped_bytes: Some(pending.dropped_bytes),
                replaced_items: Some(pending.replaced_items),
                terminal_evidence: Some(TerminalEvidencePendingInfo {
                    reservation_id: pending.binding.reservation_id.clone(),
                    pending_token: format!("subscription:{}", pending.binding.reservation_id),
                }),
            });
        }
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let poll = self
            .central
            .poll_notification(&options.peer_id, &selector, &options.consumer)
            .await
            .map_err(fail)?;
        let empty = |kind: &str, cause: Option<&str>| NotificationPollInfo {
            kind: kind.to_owned(),
            value: None,
            receipt: None,
            provenance: None,
            source_generation: None,
            source_ordinal: None,
            cause: cause.map(str::to_owned),
            peer_id: None,
            generation: None,
            skipped_records: None,
            dropped_items: None,
            dropped_bytes: None,
            replaced_items: None,
            terminal_evidence: None,
        };
        Ok(match poll {
            NotificationPoll::Value(value) => {
                bump(&self.counters.notification_values);
                NotificationPollInfo {
                    value: Some(Buffer::from(value)),
                    ..empty("value", None)
                }
            }
            NotificationPoll::ValueWithReceipt { value, receipt } => {
                bump(&self.counters.notification_values);
                NotificationPollInfo {
                    value: Some(Buffer::from(value)),
                    receipt: Some(NotificationReceiptInfo {
                        received_at_utc_ms: receipt.received_at_utc_ms,
                        received_at_monotonic_ms: receipt.received_at_monotonic_ms,
                        clock_id: receipt.clock_id,
                        origin: "native".to_owned(),
                    }),
                    ..empty("value", None)
                }
            }
            NotificationPoll::ValueWithProvenance {
                value,
                receipt,
                provenance,
                source_generation,
                source_ordinal,
            } => {
                bump(&self.counters.notification_values);
                NotificationPollInfo {
                    value: Some(Buffer::from(value)),
                    receipt: receipt.map(|receipt| NotificationReceiptInfo {
                        received_at_utc_ms: receipt.received_at_utc_ms,
                        received_at_monotonic_ms: receipt.received_at_monotonic_ms,
                        clock_id: receipt.clock_id,
                        origin: "native".to_owned(),
                    }),
                    provenance: Some(provenance.as_str().to_owned()),
                    source_generation: Some(source_generation.to_string()),
                    source_ordinal: Some(source_ordinal.to_string()),
                    ..empty("value", None)
                }
            }
            NotificationPoll::PeerSourceLoss {
                peer_id,
                generation,
                skipped_records,
            } => NotificationPollInfo {
                peer_id: Some(peer_id),
                generation: Some(generation.to_string()),
                skipped_records: skipped_records.map(|count| count.to_string()),
                ..empty("peer-source-loss", None)
            },
            NotificationPoll::Empty => empty("empty", None),
            NotificationPoll::SourceFailed(error) => return Err(fail(error)),
            // This is the established V1 entrypoint. A recovery offer is
            // intentionally represented as the same structured source
            // failure V1 has always understood, never as a new poll kind.
            NotificationPoll::SourceFailureRecovery(offer) => {
                return Err(fail(offer.error.unwrap_or_else(|| {
                    DesktopError::new(
                        BleErrorCode::ProtocolMalformed,
                        BleErrorDomain::Restoration,
                        "gatt.notification.source-failure-recovery",
                    )
                    .with_detail("historical recovery offer has no producer error evidence")
                })));
            }
            NotificationPoll::Terminal(terminal) => NotificationPollInfo {
                dropped_items: Some(number_wire(terminal.dropped_items(), OP).map_err(to_napi)?),
                dropped_bytes: Some(number_wire(terminal.dropped_bytes(), OP).map_err(to_napi)?),
                replaced_items: Some(number_wire(terminal.replaced_items(), OP).map_err(to_napi)?),
                terminal_evidence: {
                    let key = Self::subscription_terminal_key(
                        &options.peer_id,
                        &options.selector,
                        &options.consumer,
                    );
                    let binding = self
                        .subscription_terminal_evidence
                        .lock()
                        .map_err(|_| {
                            to_napi(DispatchError::new(
                                BleErrorCode::LifecycleInvalidState.as_str(),
                                BleErrorDomain::Stream.as_str(),
                                OP,
                                "subscription binding lock failed",
                            ))
                        })?
                        .get(&key)
                        .cloned();
                    if let Some(binding) = binding {
                        self.pending_subscription_terminals
                            .lock()
                            .map_err(|_| {
                                to_napi(DispatchError::new(
                                    BleErrorCode::LifecycleInvalidState.as_str(),
                                    BleErrorDomain::Stream.as_str(),
                                    OP,
                                    "subscription terminal lock failed",
                                ))
                            })?
                            .entry(key)
                            .or_insert(PendingSubscriptionTerminal {
                                binding: binding.clone(),
                                reason: terminal.reason().to_owned(),
                                dropped_items: number_wire(terminal.dropped_items(), OP)
                                    .map_err(to_napi)?,
                                dropped_bytes: number_wire(terminal.dropped_bytes(), OP)
                                    .map_err(to_napi)?,
                                replaced_items: number_wire(terminal.replaced_items(), OP)
                                    .map_err(to_napi)?,
                                source_failure: None,
                                source_error: None,
                            });
                        Some(TerminalEvidencePendingInfo {
                            reservation_id: binding.reservation_id.clone(),
                            pending_token: format!("subscription:{}", binding.reservation_id),
                        })
                    } else {
                        None
                    }
                },
                ..empty("terminal", Some(terminal.reason()))
            },
            NotificationPoll::Invalidated(InvalidationCause::ServicesChanged) => {
                empty("invalidated", Some("services-changed"))
            }
            NotificationPoll::Invalidated(InvalidationCause::LinkEnded) => {
                empty("invalidated", Some("link-ended"))
            }
            NotificationPoll::Invalidated(InvalidationCause::AdapterReset) => {
                empty("invalidated", Some("adapter-reset"))
            }
            NotificationPoll::Closed => empty("closed", None),
        })
    }

    /// Explicitly negotiated V2 notification poll. This is separate from
    /// `poll_notification` so installed 5.2.1 clients continue to receive
    /// their closed result vocabulary even when the source has retained a
    /// recoverable oversized failure.
    #[napi(catch_unwind)]
    pub async fn poll_notification_v2(
        &self,
        options: SubscriptionOptions,
    ) -> Result<NotificationPollV2Info> {
        const OP: &str = "dispatch.poll-notification-v2";
        let terminal_key =
            Self::subscription_terminal_key(&options.peer_id, &options.selector, &options.consumer);
        if let Some(pending) = self
            .pending_subscription_terminals
            .lock()
            .map_err(|_| {
                to_napi(DispatchError::new(
                    BleErrorCode::LifecycleInvalidState.as_str(),
                    BleErrorDomain::Stream.as_str(),
                    OP,
                    "subscription terminal lock failed",
                ))
            })?
            .get(&terminal_key)
            .cloned()
        {
            return Ok(NotificationPollV2Info {
                kind: if pending.source_failure.is_some() {
                    "source-failed".to_owned()
                } else {
                    "terminal".to_owned()
                },
                source_failure: pending.source_failure,
                value: None,
                receipt: None,
                provenance: None,
                source_generation: None,
                source_ordinal: None,
                cause: Some(pending.reason),
                peer_id: None,
                generation: None,
                skipped_records: None,
                dropped_items: Some(pending.dropped_items),
                dropped_bytes: Some(pending.dropped_bytes),
                replaced_items: Some(pending.replaced_items),
                recovery: None,
                recovery_error: None,
                terminal_evidence: Some(TerminalEvidencePendingInfo {
                    reservation_id: pending.binding.reservation_id.clone(),
                    pending_token: format!("subscription:{}", pending.binding.reservation_id),
                }),
            });
        }
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let poll = self
            .central
            .poll_notification(&options.peer_id, &selector, &options.consumer)
            .await
            .map_err(fail)?;
        let empty = |kind: &str, cause: Option<&str>| NotificationPollV2Info {
            kind: kind.to_owned(),
            source_failure: None,
            value: None,
            receipt: None,
            provenance: None,
            source_generation: None,
            source_ordinal: None,
            cause: cause.map(str::to_owned),
            peer_id: None,
            generation: None,
            skipped_records: None,
            dropped_items: None,
            dropped_bytes: None,
            replaced_items: None,
            recovery: None,
            recovery_error: None,
            terminal_evidence: None,
        };
        Ok(match poll {
            NotificationPoll::Value(value) => {
                bump(&self.counters.notification_values);
                NotificationPollV2Info {
                    value: Some(Buffer::from(value)),
                    ..empty("value", None)
                }
            }
            NotificationPoll::ValueWithReceipt { value, receipt } => {
                bump(&self.counters.notification_values);
                NotificationPollV2Info {
                    value: Some(Buffer::from(value)),
                    receipt: Some(NotificationReceiptInfo {
                        received_at_utc_ms: receipt.received_at_utc_ms,
                        received_at_monotonic_ms: receipt.received_at_monotonic_ms,
                        clock_id: receipt.clock_id,
                        origin: "native".to_owned(),
                    }),
                    ..empty("value", None)
                }
            }
            NotificationPoll::ValueWithProvenance {
                value,
                receipt,
                provenance,
                source_generation,
                source_ordinal,
            } => {
                bump(&self.counters.notification_values);
                NotificationPollV2Info {
                    value: Some(Buffer::from(value)),
                    receipt: receipt.map(|receipt| NotificationReceiptInfo {
                        received_at_utc_ms: receipt.received_at_utc_ms,
                        received_at_monotonic_ms: receipt.received_at_monotonic_ms,
                        clock_id: receipt.clock_id,
                        origin: "native".to_owned(),
                    }),
                    provenance: Some(provenance.as_str().to_owned()),
                    source_generation: Some(source_generation.to_string()),
                    source_ordinal: Some(source_ordinal.to_string()),
                    ..empty("value", None)
                }
            }
            NotificationPoll::PeerSourceLoss {
                peer_id,
                generation,
                skipped_records,
            } => NotificationPollV2Info {
                peer_id: Some(peer_id),
                generation: Some(generation.to_string()),
                skipped_records: skipped_records.map(|count| count.to_string()),
                ..empty("peer-source-loss", None)
            },
            NotificationPoll::Empty => empty("empty", None),
            NotificationPoll::SourceFailed(error) => {
                let Some(terminal_evidence) = self
                    .retain_subscription_source_failure(&terminal_key, &error, OP)
                    .map_err(to_napi)?
                else {
                    return Err(fail(error));
                };
                NotificationPollV2Info {
                    source_failure: Some(DispatchError::from(error).wire_message()),
                    terminal_evidence: Some(terminal_evidence),
                    ..empty("source-failed", Some("source-failed"))
                }
            }
            NotificationPoll::SourceFailureRecovery(offer) => NotificationPollV2Info {
                recovery_error: offer
                    .error
                    .as_ref()
                    .map(|error| DispatchError::from(error.clone()).wire_message()),
                recovery: Some(PeerSourceFailureRecoveryDescriptorInfo {
                    recipient_lease: Some(offer.recipient_lease),
                    ..peer_source_failure_descriptor_info(offer.descriptor)
                }),
                ..empty("source-failure-recovery", None)
            },
            NotificationPoll::Terminal(terminal) => NotificationPollV2Info {
                dropped_items: Some(number_wire(terminal.dropped_items(), OP).map_err(to_napi)?),
                dropped_bytes: Some(number_wire(terminal.dropped_bytes(), OP).map_err(to_napi)?),
                replaced_items: Some(number_wire(terminal.replaced_items(), OP).map_err(to_napi)?),
                ..empty("terminal", Some(terminal.reason()))
            },
            NotificationPoll::Invalidated(InvalidationCause::ServicesChanged) => {
                empty("invalidated", Some("services-changed"))
            }
            NotificationPoll::Invalidated(InvalidationCause::LinkEnded) => {
                empty("invalidated", Some("link-ended"))
            }
            NotificationPoll::Invalidated(InvalidationCause::AdapterReset) => {
                empty("invalidated", Some("adapter-reset"))
            }
            NotificationPoll::Closed => empty("closed", None),
        })
    }

    /// Read one exact bounded page from an offer observed through
    /// `poll_notification_v2`. The central and radio both validate the full
    /// descriptor; this method cannot forge or broaden an offer.
    #[napi(catch_unwind)]
    pub async fn read_peer_notification_failure_recovery(
        &self,
        options: PeerSourceFailureRecoveryReadOptions,
    ) -> Result<PeerSourceFailureRecoveryChunkInfo> {
        const OP: &str = "dispatch.peer-source-failure-recovery.read";
        let descriptor =
            peer_source_failure_descriptor_from_info(options.descriptor, OP).map_err(to_napi)?;
        let offset = ordered_u64(&options.offset, OP).map_err(to_napi)?;
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let chunk = self
            .central
            .read_peer_notification_failure_recovery(
                &descriptor,
                &options.peer_id,
                &selector,
                &options.consumer,
                &options.recipient_lease,
                offset,
            )
            .await
            .map_err(fail)?;
        Ok(PeerSourceFailureRecoveryChunkInfo {
            offset: chunk.offset.to_string(),
            next_offset: chunk.next_offset.to_string(),
            bytes: Buffer::from(chunk.bytes),
            done: chunk.done,
        })
    }

    /// Commit one completely read retained offer. Incomplete, stale, foreign
    /// or reconnect-invalidated descriptors are refused without advancing the
    /// producer's source head.
    #[napi(catch_unwind)]
    pub async fn acknowledge_peer_notification_failure_recovery(
        &self,
        options: PeerSourceFailureRecoveryAcknowledgeOptions,
    ) -> Result<()> {
        const OP: &str = "dispatch.peer-source-failure-recovery.ack";
        let descriptor =
            peer_source_failure_descriptor_from_info(options.descriptor, OP).map_err(to_napi)?;
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        self.central
            .ack_peer_notification_failure_recovery(
                &descriptor,
                &options.peer_id,
                &selector,
                &options.consumer,
                &options.recipient_lease,
            )
            .await
            .map_err(fail)
    }

    /// Unsubscribe one consumer; returns whether the physical CCCD was
    /// disabled (true when the last consumer leaves).
    #[napi(catch_unwind)]
    pub async fn unsubscribe(&self, options: SubscriptionOptions) -> Result<bool> {
        let selector = selector_of(&options.selector).map_err(to_napi)?;
        let ctl = self
            .control(
                options.timeout_ms,
                options.ticket.as_deref(),
                "dispatch.unsubscribe",
            )
            .map_err(to_napi)?;
        bump(&self.counters.unsubscribe);
        self.central
            .unsubscribe(&options.peer_id, &selector, &options.consumer, ctl)
            .await
            .map_err(fail)
    }

    /// Cancel one live operation by core op id; returns the winning
    /// terminal, never a guess. Prefer tickets, which also cover a cancel
    /// that arrives before the id exists.
    #[napi(catch_unwind)]
    pub async fn cancel_operation(&self, operation_id: String) -> Result<CancelInfo> {
        let id = OperationId::new(operation_id).map_err(|error| to_napi(error.into()))?;
        bump(&self.counters.cancel);
        let outcome = self.central.cancel_operation(&id).await.map_err(fail)?;
        Ok(cancel_info(&outcome))
    }

    /// Shut the central down: stops the scan, releases ops, closes the
    /// radio. Idempotent; later ops refuse loudly. Resolves with the
    /// authoritative shutdown report: every release failure the core
    /// recorded, every radio scope that did not release, and a failed final
    /// scan stop — never a clean answer over a failed release.
    #[napi(catch_unwind)]
    pub async fn close(&self) -> Result<CloseReportInfo> {
        let _admission = self.recording_start_gate.lock().await;
        self.process_closing.store(true, Ordering::SeqCst);
        self.central.seal_ordered_recording_registration();
        if !self
            .recording_reclaim_requests
            .lock()
            .map_err(|_| Error::from_reason("reclaim request registry interrupted"))?
            .is_empty()
        {
            return Ok(CloseReportInfo {
                state: "release-failed".into(),
                failures: vec![CloseFailureInfo {
                    resource_kind: "ordered-recording-reclaim".into(),
                    error: DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Cleanup.as_str(),
                        "dispatch.close.reclaim-pending",
                        "recording reclaim receipt remains retained; complete cleanup and retry",
                    )
                    .wire_message(),
                }],
            });
        }
        let starts: Vec<_> = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .values()
            .cloned()
            .collect();
        for slot in starts {
            let pending = match slot.try_lock() {
                Ok(state) => state.launch_pending,
                Err(_) => true,
            };
            if pending {
                return Ok(CloseReportInfo {
                    state: "release-failed".into(),
                    failures: vec![CloseFailureInfo {
                        resource_kind: "ordered-recording".into(),
                        error: DispatchError::new(
                            BleErrorCode::LifecycleInvalidState.as_str(),
                            BleErrorDomain::Cleanup.as_str(),
                            "dispatch.close.recording-start-pending",
                            "ordered recording start remains pending; retry shutdown",
                        )
                        .wire_message(),
                    }],
                });
            }
        }
        let owners =
            ubm_desktop::continuation_journal::JournalRegistry::supervised_ordered_for_central(
                &self.central,
            )
            .map_err(|_| Error::from_reason("ordered recorder owner enumeration failed"))?;
        let mut failures = Vec::new();
        for owner in owners {
            let receipt = owner.shutdown_host_receipt().await;
            if receipt["recording"]["state"] != "finished"
                || !matches!(
                    receipt["hostCleanup"]["state"].as_str(),
                    Some("released" | "not-applicable")
                )
            {
                failures.push(CloseFailureInfo {
                    resource_kind: "ordered-recording".into(),
                    error: DispatchError::new(
                        BleErrorCode::LifecycleInvalidState.as_str(),
                        BleErrorDomain::Cleanup.as_str(),
                        "dispatch.close.recording-pending",
                        "ordered recording cleanup remains pending; drain and retry",
                    )
                    .wire_message(),
                });
            }
        }
        if !failures.is_empty() {
            return Ok(CloseReportInfo {
                state: "release-failed".into(),
                failures,
            });
        }
        let starts: Vec<_> = self
            .ordered_recording_starts
            .lock()
            .map_err(|_| Error::from_reason("recording start registry interrupted"))?
            .values()
            .cloned()
            .collect();
        for slot in starts {
            let retained = match slot.try_lock() {
                Ok(state) => state.signature.is_some(),
                Err(_) => true,
            };
            if retained {
                return Ok(CloseReportInfo { state: "release-failed".into(), failures: vec![CloseFailureInfo { resource_kind: "ordered-recording-receipt".into(), error: DispatchError::new(BleErrorCode::LifecycleInvalidState.as_str(), BleErrorDomain::Cleanup.as_str(), "dispatch.close.recording-receipt-pending", "ordered recording start receipt remains retained; retire and retry shutdown").wire_message() }] });
            }
        }
        self.continuation.engine.stop_recovery();
        let report = self.central.shutdown().await;
        if report.is_released() {
            let joined = self
                .joined_scan_evidence
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let failures = self
                .scan_terminal_failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !joined.failures.is_empty() || !joined.local_debts.is_empty() || !failures.is_empty()
            {
                return Ok(CloseReportInfo { state: "release-failed".into(), failures: vec![CloseFailureInfo { resource_kind: "scan".into(), error: DispatchError::new(BleErrorCode::LifecycleInvalidState.as_str(), BleErrorDomain::Cleanup.as_str(), "dispatch.close.scan-terminal-pending", "scan terminal evidence remains pending; retry recovery before shutdown").wire_message() }] });
            }
            drop(failures);
            drop(joined);
            self.terminal_evidence
                .lock()
                .map_err(|_| Error::from_reason("terminal evidence lifecycle interrupted"))?
                .take();
            self.continuation
                .engine
                .recording_registry()
                .release_idle_after_host_shutdown()
                .map_err(|error| Error::from_reason(error.to_string()))?;
        }
        if let Ok(mut function) = self.waker.function.lock() {
            function.take();
        }
        Ok(close_report_info(&report))
    }

    /// Stage one synthetic advertisement (synthetic radio only).
    #[napi(catch_unwind)]
    pub async fn stage_advertisement(&self, input: StageAdvertisementInput) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-advertisement")
            .map_err(to_napi)?;
        let snapshot = staged_snapshot(&input).map_err(to_napi)?;
        radio
            .push_event(RadioEvent::Advertisement(snapshot))
            .map_err(fail)?;
        Ok(())
    }

    /// Stage OS-directory records on the explicit synthetic boundary only.
    #[napi(catch_unwind)]
    pub fn stage_known_directory_peers(&self, peers: Vec<StageDirectoryPeer>) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-known-directory")
            .map_err(to_napi)?;
        radio.set_known_directory_peers(
            peers
                .into_iter()
                .map(|peer| ubm_desktop::DirectoryPeer {
                    peer_id: peer.peer_id,
                    name: peer.name,
                    connection: "unknown",
                })
                .collect(),
        );
        Ok(())
    }

    #[napi(catch_unwind)]
    pub fn stage_directory_peers(&self, peers: Vec<StageDirectoryPeer>) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-directory-peers")
            .map_err(to_napi)?;
        radio.set_directory_peers(
            peers
                .into_iter()
                .map(|peer| ubm_desktop::DirectoryPeer {
                    peer_id: peer.peer_id,
                    name: peer.name,
                    connection: "connected",
                })
                .collect(),
        );
        Ok(())
    }

    /// Settle an exact synthetic native marker write.
    #[napi(catch_unwind)]
    pub fn stage_settle_marker_write(
        &self,
        collection_id: String,
        marker_id: String,
    ) -> Result<()> {
        let collection =
            ordered_u64(&collection_id, "dispatch.stage-marker-settlement").map_err(to_napi)?;
        let marker =
            ordered_u64(&marker_id, "dispatch.stage-marker-settlement").map_err(to_napi)?;
        self.central
            .boundary()
            .synthetic("dispatch.stage-marker-settlement")
            .map_err(to_napi)?
            .settle_marker_write(collection, marker);
        Ok(())
    }

    /// Set the synthetic discovery snapshot identity; production radios reject staging.
    #[napi(catch_unwind)]
    pub fn stage_gatt_snapshot_identity(
        &self,
        peer_id: String,
        owner: String,
        attachment: String,
        revision: String,
    ) -> Result<()> {
        let attachment =
            ordered_u64(&attachment, "dispatch.stage-gatt-identity").map_err(to_napi)?;
        let revision = ordered_u64(&revision, "dispatch.stage-gatt-identity").map_err(to_napi)?;
        self.central
            .boundary()
            .synthetic("dispatch.stage-gatt-identity")
            .map_err(to_napi)?
            .set_gatt_snapshot_identity(
                &peer_id,
                ubm_desktop::boundary::GattSnapshotIdentity {
                    owner,
                    attachment,
                    revision,
                },
            );
        Ok(())
    }

    /// Stage the synthetic GATT database for one peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_services(&self, peer_id: String, services: Vec<StageService>) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-services")
            .map_err(to_napi)?;
        radio.set_services(&peer_id, staged_services(&services));
        Ok(())
    }

    /// Stage the synthetic OS-measured ATT MTU for one peer (synthetic
    /// only): writes fail closed without a measured maximum, never guess.
    #[napi(catch_unwind)]
    pub async fn stage_mtu(&self, peer_id: String, mtu: u32) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-mtu")
            .map_err(to_napi)?;
        let mtu = u16::try_from(mtu).map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.stage-mtu",
                "mtu out of range",
            ))
        })?;
        radio.set_mtu(&peer_id, mtu);
        Ok(())
    }

    /// Inject one source-wide loss control on the synthetic FIFO.
    #[napi(catch_unwind)]
    pub fn stage_ordered_source_loss(&self, peer_id: String, count: Option<String>) -> Result<()> {
        let count = count
            .as_deref()
            .map(|value| ordered_u64(value, "dispatch.ordered.stage-loss"))
            .transpose()
            .map_err(to_napi)?;
        self.central
            .boundary()
            .synthetic("dispatch.ordered.stage-loss")
            .map_err(to_napi)?
            .stage_ordered_source_loss(&peer_id, count)
            .map_err(fail)
    }

    /// Inject a deterministic typed failure into the synthetic source only.
    #[napi(catch_unwind)]
    pub fn stage_ordered_failure_observation(
        &self,
        peer_id: String,
        collection_id: String,
        label: String,
    ) -> Result<()> {
        use ubm_core::ordered_notifications::{
            FailureMetadataEntry, FailurePlatformDetail, FailureValue,
        };
        let collection =
            ordered_u64(&collection_id, "dispatch.ordered.stage-failure").map_err(to_napi)?;
        let mut platform = PlatformDetail::new("synthetic", "source-failed");
        platform.metadata_entries = Some(vec![
            ubm_desktop::errors::PlatformMetadataEntry {
                key: "duplicate".into(),
                value: PlatformValue::Int(i64::MIN),
            },
            ubm_desktop::errors::PlatformMetadataEntry {
                key: "duplicate".into(),
                value: PlatformValue::Text(label.clone()),
            },
        ]);
        let mut failure = ubm_desktop::ordered_notification_groups::failure_from_desktop(
            &DesktopError::new(
                BleErrorCode::PlatformFailure,
                BleErrorDomain::Gatt,
                "synthetic.source",
            )
            .with_platform(platform),
        );
        failure.platform_cleanup.push(FailurePlatformDetail {
            domain: "synthetic-cleanup".into(),
            code: label,
            message: None,
            metadata: Default::default(),
            metadata_entries: Some(vec![FailureMetadataEntry {
                key: "retry".into(),
                value: FailureValue::Bool(false),
            }]),
            cleanup: Vec::new(),
            cleanup_failures: Vec::new(),
        });
        self.central
            .boundary()
            .synthetic("dispatch.ordered.stage-failure")
            .map_err(to_napi)?
            .stage_ordered_failure_observation(&peer_id, collection, failure)
            .map_err(fail)
    }

    /// Stage one synthetic notification (synthetic radio only).
    #[napi(catch_unwind)]
    pub async fn stage_notification(&self, input: StageNotificationInput) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-notification")
            .map_err(to_napi)?;
        let epoch = match input.epoch {
            Some(staged) => u64::from(staged),
            None => {
                self.central
                    .routing_epoch_for_instance(
                        &input.peer_id,
                        &input.service_uuid,
                        u64::from(input.service_occurrence.unwrap_or(0)),
                        &input.characteristic_uuid,
                        u64::from(input.characteristic_occurrence.unwrap_or(0)),
                    )
                    .await
            }
        };
        let event = if let Some(failure) = input.source_failure {
            RadioEvent::NotificationSourceFailed {
                peer_id: input.peer_id,
                service_uuid: input.service_uuid,
                service_occurrence: u64::from(input.service_occurrence.unwrap_or(0)),
                characteristic_uuid: input.characteristic_uuid,
                characteristic_occurrence: u64::from(input.characteristic_occurrence.unwrap_or(0)),
                epoch,
                error: DesktopError::new(
                    BleErrorCode::PlatformFailure,
                    BleErrorDomain::Gatt,
                    "gatt.notification",
                )
                .with_platform(staged_platform(failure)),
            }
        } else {
            RadioEvent::Notification {
                peer_id: input.peer_id,
                service_uuid: input.service_uuid,
                service_occurrence: u64::from(input.service_occurrence.unwrap_or(0)),
                characteristic_uuid: input.characteristic_uuid,
                characteristic_occurrence: u64::from(input.characteristic_occurrence.unwrap_or(0)),
                epoch,
                value: input.value.as_ref().to_vec(),
            }
        };
        radio.try_push_event(event).map_err(fail)?;
        Ok(())
    }

    /// Stage the radio losing `lost` notifications of one characteristic
    /// instance before they reached the central (synthetic only; finding
    /// 131): the core applies each consumer's overflow policy.
    #[napi(catch_unwind)]
    pub async fn stage_notifications_lost(
        &self,
        input: StageNotificationTarget,
        lost: u32,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-notifications-lost")
            .map_err(to_napi)?;
        let epoch = match input.epoch {
            Some(staged) => u64::from(staged),
            None => {
                self.central
                    .routing_epoch_for_instance(
                        &input.peer_id,
                        &input.service_uuid,
                        u64::from(input.service_occurrence.unwrap_or(0)),
                        &input.characteristic_uuid,
                        u64::from(input.characteristic_occurrence.unwrap_or(0)),
                    )
                    .await
            }
        };
        radio
            .push_event(RadioEvent::NotificationsLost {
                peer_id: input.peer_id,
                service_uuid: input.service_uuid,
                service_occurrence: u64::from(input.service_occurrence.unwrap_or(0)),
                characteristic_uuid: input.characteristic_uuid,
                characteristic_occurrence: u64::from(input.characteristic_occurrence.unwrap_or(0)),
                epoch,
                lost: u64::from(lost),
            })
            .map_err(fail)?;
        Ok(())
    }

    /// Park one synthetic radio op until unblocked (synthetic only):
    /// deterministic deadline/cancel proofs.
    #[napi(catch_unwind)]
    pub async fn block_radio_op(&self, op: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.block-radio-op")
            .map_err(to_napi)?;
        let parsed = fault_op(&op).map_err(to_napi)?;
        radio.block_op(parsed);
        Ok(())
    }

    /// Script the next call of one synthetic radio op to fail with `detail`
    /// (synthetic only).
    #[napi(catch_unwind)]
    pub async fn fail_next_radio_op(&self, op: String, detail: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.fail-next-radio-op")
            .map_err(to_napi)?;
        let parsed = fault_op(&op).map_err(to_napi)?;
        radio.fail_next(parsed, &detail);
        Ok(())
    }

    /// Script the next call of one synthetic radio op to fail with `detail`
    /// and the platform's structured answer (synthetic only, finding 113).
    #[napi(catch_unwind)]
    pub async fn fail_next_radio_op_with_platform(
        &self,
        op: String,
        detail: String,
        platform: StagePlatformDetail,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.fail-next-radio-op-with-platform")
            .map_err(to_napi)?;
        let parsed = fault_op(&op).map_err(to_napi)?;
        radio.fail_next_with_platform(parsed, &detail, staged_platform(platform));
        Ok(())
    }

    /// Stage the synthetic OS answer to a successful release (never production).
    #[napi(catch_unwind)]
    pub async fn stage_disconnect_observation(
        &self,
        peer_id: String,
        platform: StagePlatformDetail,
    ) -> Result<()> {
        self.central
            .boundary()
            .synthetic("dispatch.stage-disconnect-observation")
            .map_err(to_napi)?
            .set_disconnect_observation(&peer_id, staged_platform(platform));
        Ok(())
    }

    /// Stage the synthetic connected RSSI for one peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_rssi(&self, peer_id: String, rssi: i32) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-rssi")
            .map_err(to_napi)?;
        let rssi = i16::try_from(rssi).map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.stage-rssi",
                "rssi out of range",
            ))
        })?;
        radio.set_rssi(&peer_id, rssi);
        Ok(())
    }

    /// Stage the synthetic effective ATT MTU for one peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_effective_mtu(&self, peer_id: String, mtu: i32) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-effective-mtu")
            .map_err(to_napi)?;
        let mtu = u16::try_from(mtu).map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.stage-effective-mtu",
                "mtu out of range",
            ))
        })?;
        radio.set_effective_mtu(&peer_id, mtu);
        Ok(())
    }

    /// Stage what the synthetic radio says characteristic reads are
    /// (`read-response` | `read-or-notification`, synthetic only): models a
    /// radio that reports read responses and notifications through one
    /// callback (CoreBluetooth reading a notifying characteristic).
    #[napi(catch_unwind)]
    pub async fn stage_read_provenance(&self, provenance: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-read-provenance")
            .map_err(to_napi)?;
        let provenance = ubm_desktop::ReadProvenance::from_wire(&provenance).ok_or_else(|| {
            to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.stage-read-provenance",
                "provenance must be read-response or read-or-notification",
            ))
        })?;
        radio.script_read_provenance(provenance);
        Ok(())
    }

    /// Stage the synthetic adapter power state (synthetic only); with
    /// `announce` the radio also reports the change as an OS event.
    #[napi(catch_unwind)]
    pub async fn stage_adapter_state(&self, state: String, announce: Option<bool>) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-adapter-state")
            .map_err(to_napi)?;
        let parsed =
            parse_adapter_power(&state, "dispatch.stage-adapter-state").map_err(to_napi)?;
        radio.set_adapter_state(parsed);
        if announce.unwrap_or(false) {
            radio
                .push_event(RadioEvent::AdapterState(parsed))
                .map_err(fail)?;
        }
        Ok(())
    }

    /// Stage an OS-reported link loss for one peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_link_loss(&self, peer_id: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-link-loss")
            .map_err(to_napi)?;
        radio
            .push_event(RadioEvent::Disconnected(peer_id))
            .map_err(fail)?;
        Ok(())
    }

    /// Stage an OS-reported GATT database change for one peer (synthetic
    /// only).
    #[napi(catch_unwind)]
    pub async fn stage_services_changed(&self, peer_id: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-services-changed")
            .map_err(to_napi)?;
        radio
            .push_event(RadioEvent::ServicesChanged(peer_id))
            .map_err(fail)?;
        Ok(())
    }

    /// Script the delivery the synthetic radio reports for later CCCD
    /// enables (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_observed_delivery(&self, delivery: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-observed-delivery")
            .map_err(to_napi)?;
        let observed = match delivery.as_str() {
            "notification" => ObservedDelivery::Notification,
            "indication" => ObservedDelivery::Indication,
            "unknown" => ObservedDelivery::Unknown,
            other => {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.stage-observed-delivery",
                    format!("unknown delivery {other:?}"),
                )));
            }
        };
        radio.script_observed_delivery(observed);
        Ok(())
    }

    /// Delivery requirements the synthetic radio received, in order
    /// (`null` = no requirement; synthetic only).
    #[napi(catch_unwind)]
    pub async fn staged_delivery_requests(&self) -> Result<Vec<Option<String>>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-delivery-requests")
            .map_err(to_napi)?;
        Ok(radio
            .delivery_requests()
            .into_iter()
            .map(|mode| mode.map(|mode| mode.as_str().to_owned()))
            .collect())
    }

    /// Stage the synthetic adapter authorization (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_adapter_authorization(
        &self,
        authorization: String,
        announce: Option<bool>,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-adapter-authorization")
            .map_err(to_napi)?;
        let parsed = match authorization.as_str() {
            "granted" => AdapterAuthorization::Granted,
            "denied" => AdapterAuthorization::Denied,
            "restricted" => AdapterAuthorization::Restricted,
            "not-determined" => AdapterAuthorization::NotDetermined,
            other => {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.stage-adapter-authorization",
                    format!("unknown authorization {other:?}"),
                )));
            }
        };
        radio.set_adapter_authorization(parsed);
        if announce.unwrap_or(false) {
            radio
                .push_event(RadioEvent::AdapterAuthorization(parsed))
                .map_err(fail)?;
        }
        Ok(())
    }

    /// Stage an adapter loss the power state does not show (synthetic
    /// only): `removed` / `daemon-restarted` (or any loss cause).
    #[napi(catch_unwind)]
    pub async fn stage_adapter_reset(&self, cause: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-adapter-reset")
            .map_err(to_napi)?;
        radio
            .push_event(RadioEvent::AdapterLost(
                parse_loss_cause(&cause).map_err(to_napi)?,
            ))
            .map_err(fail)?;
        Ok(())
    }

    /// The duplicate policy each synthetic scan start handed the radio, in
    /// order (what the OS scan filter would have applied).
    #[napi(catch_unwind)]
    pub async fn staged_scan_duplicate_policies(&self) -> Result<Vec<String>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-scan-duplicate-policies")
            .map_err(to_napi)?;
        Ok(radio
            .scan_filters()
            .into_iter()
            .map(|filter| filter.duplicates.as_str().to_owned())
            .collect())
    }

    /// Every call the synthetic radio received, in order (synthetic only):
    /// a harness waits on it to know an operation reached the radio.
    #[napi(catch_unwind)]
    pub async fn staged_radio_calls(&self) -> Result<Vec<String>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-radio-calls")
            .map_err(to_napi)?;
        Ok(radio.calls())
    }

    /// The OS name-prefix filter each synthetic scan start handed the radio,
    /// in order (`null` = none; the BlueZ `Pattern`, finding 89).
    #[napi(catch_unwind)]
    pub async fn staged_scan_name_prefixes(&self) -> Result<Vec<Option<String>>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-scan-name-prefixes")
            .map_err(to_napi)?;
        Ok(radio
            .scan_filters()
            .into_iter()
            .map(|filter| filter.name_prefix)
            .collect())
    }

    /// Stage a peer's link-security facts (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_security(
        &self,
        peer_id: String,
        bond: String,
        pairing_possible: Option<bool>,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-security")
            .map_err(to_napi)?;
        radio.set_security(
            &peer_id,
            SecurityState {
                bond: parse_bond(&bond).map_err(to_napi)?,
                pairing_possible,
            },
        );
        Ok(())
    }

    /// Script what the next ceremony with a peer ends as (synthetic only):
    /// `paired` / `already-paired` (with `bond`), `rejected` (with
    /// `reason`) or `cancelled`.
    #[napi(catch_unwind)]
    pub async fn stage_pair_outcome(
        &self,
        peer_id: String,
        outcome: String,
        reason: Option<String>,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-pair-outcome")
            .map_err(to_napi)?;
        let bonded = SecurityState {
            bond: ubm_desktop::BondState::Bonded,
            pairing_possible: Some(true),
        };
        let parsed = match outcome.as_str() {
            "paired" => PairOutcome::Paired(bonded),
            "already-paired" => PairOutcome::AlreadyPaired(bonded),
            "rejected" => PairOutcome::Rejected(reason),
            "cancelled" => PairOutcome::Cancelled,
            other => {
                return Err(to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.stage-pair-outcome",
                    format!("unknown pair outcome {other:?}"),
                )));
            }
        };
        radio.script_pair_outcome(&peer_id, parsed);
        Ok(())
    }

    /// Stage per-mode write limits for a peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_write_limits(
        &self,
        peer_id: String,
        with_response: u32,
        without_response: u32,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-write-limits")
            .map_err(to_napi)?;
        let bound = |value: u32| {
            u16::try_from(value).map_err(|_| {
                to_napi(DispatchError::new(
                    BleErrorCode::ArgumentInvalid.as_str(),
                    BleErrorDomain::Core.as_str(),
                    "dispatch.stage-write-limits",
                    "limit out of range",
                ))
            })
        };
        radio.set_write_limits(
            &peer_id,
            WriteLimits {
                with_response: bound(with_response)?,
                without_response: bound(without_response)?,
            },
        );
        Ok(())
    }

    /// Stage an address the synthetic radio resolves to `peer_id`, with its
    /// type (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_address(
        &self,
        address: String,
        address_type: String,
        peer_id: String,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-address")
            .map_err(to_napi)?;
        let parsed = parse_address_type(&address_type).map_err(to_napi)?;
        radio.set_address(&address, parsed, &peer_id);
        radio.set_address_type(&peer_id, parsed);
        Ok(())
    }

    /// Stage characteristic facts beyond the core bits for one
    /// characteristic instance of a peer (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_characteristic_access(
        &self,
        input: StageNotificationTarget,
        access: CharacteristicAccessInfo,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-characteristic-access")
            .map_err(to_napi)?;
        let key: InstanceKey = (
            input.peer_id.clone(),
            input.service_uuid,
            u64::from(input.service_occurrence.unwrap_or(0)),
            input.characteristic_uuid,
            u64::from(input.characteristic_occurrence.unwrap_or(0)),
        );
        let mut map = HashMap::new();
        map.insert(key, access_of(&access));
        radio.set_characteristic_access(&input.peer_id, map);
        Ok(())
    }

    /// Stage the value the synthetic radio answers when one characteristic
    /// instance is read (synthetic only): proves reads route to the exact
    /// instance a complete path names.
    #[napi(catch_unwind)]
    pub async fn stage_characteristic_value(
        &self,
        target: StageNotificationTarget,
        value: Buffer,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-characteristic-value")
            .map_err(to_napi)?;
        radio.set_characteristic_value(
            &target.peer_id,
            &target.service_uuid,
            u64::from(target.service_occurrence.unwrap_or(0)),
            &target.characteristic_uuid,
            u64::from(target.characteristic_occurrence.unwrap_or(0)),
            value.as_ref().to_vec(),
        );
        Ok(())
    }

    /// Every characteristic write, descriptor read and descriptor write the
    /// synthetic radio received, each with its exact instance (synthetic
    /// only).
    #[napi(catch_unwind)]
    pub async fn staged_gatt_accesses(&self) -> Result<Vec<StagedGattAccess>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-gatt-accesses")
            .map_err(to_napi)?;
        staged_gatt_accesses(radio).map_err(to_napi)
    }

    #[napi(catch_unwind)]
    pub async fn stage_acquired_gatt(
        &self,
        peer_id: String,
        options: AcquiredGattStageOptions,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-acquired-gatt")
            .map_err(to_napi)?;
        let mtu = u16::try_from(options.mtu)
            .map_err(|_| napi::Error::from_reason("acquired MTU exceeds u16"))?;
        radio
            .acquired_gatt()
            .configure(
                &peer_id,
                ubm_desktop::acquired_gatt::synthetic::SyntheticAcquisition {
                    write: options.write,
                    notify: options.notify,
                    mtu,
                },
            )
            .map_err(fail)
    }
    #[napi(catch_unwind)]
    pub async fn stage_acquired_backpressure(&self, blocked: bool) -> Result<()> {
        self.central
            .boundary()
            .synthetic("dispatch.stage-acquired-backpressure")
            .map_err(to_napi)?
            .acquired_gatt()
            .block(blocked);
        Ok(())
    }
    #[napi(catch_unwind)]
    pub async fn staged_acquired_write_values(&self) -> Result<Vec<Buffer>> {
        Ok(self
            .central
            .boundary()
            .synthetic("dispatch.staged-acquired-values")
            .map_err(to_napi)?
            .acquired_gatt()
            .writes()
            .into_iter()
            .map(Buffer::from)
            .collect())
    }
    #[napi(catch_unwind)]
    pub async fn staged_acquired_gatt_count(&self) -> Result<u32> {
        self.central
            .boundary()
            .synthetic("dispatch.staged-acquired-count")
            .map_err(to_napi)?
            .acquired_gatt()
            .active()
            .try_into()
            .map_err(|_| napi::Error::from_reason("acquired resource count exceeds u32"))
    }
    #[napi(catch_unwind)]
    pub async fn stage_acquired_notification(&self, value: Buffer) -> Result<()> {
        self.central
            .boundary()
            .synthetic("dispatch.stage-acquired-notification")
            .map_err(to_napi)?
            .acquired_gatt()
            .notify(value.to_vec());
        Ok(())
    }
    #[napi(catch_unwind)]
    pub async fn stage_acquired_hup(&self) -> Result<()> {
        self.central
            .boundary()
            .synthetic("dispatch.stage-acquired-hup")
            .map_err(to_napi)?
            .acquired_gatt()
            .hup();
        Ok(())
    }

    /// Owned write payloads accepted by the explicit synthetic radio.
    #[napi(catch_unwind)]
    pub async fn staged_write_values(&self) -> Result<Vec<Buffer>> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.staged-write-values")
            .map_err(to_napi)?;
        Ok(radio.write_values().into_iter().map(Buffer::from).collect())
    }

    /// Stage the synthetic write-without-response readiness for a peer;
    /// with `announce` the radio also reports it as an OS event (synthetic
    /// only).
    #[napi(catch_unwind)]
    pub async fn stage_write_readiness(
        &self,
        peer_id: String,
        ready: bool,
        announce: Option<bool>,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-write-readiness")
            .map_err(to_napi)?;
        radio.set_write_readiness(&peer_id, ready);
        if announce.unwrap_or(false) {
            radio
                .push_event(RadioEvent::WriteReadiness { peer_id, ready })
                .map_err(fail)?;
        }
        Ok(())
    }

    /// Stage a measured PHY on the explicit synthetic radio only.
    #[napi(catch_unwind)]
    pub async fn stage_connection_phy(
        &self,
        peer_id: String,
        tx_phy: String,
        rx_phy: String,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-connection-phy")
            .map_err(to_napi)?;
        let parse = |value: &str| match value {
            "le-1m" => Ok(ubm_desktop::BlePhy::Le1M),
            "le-2m" => Ok(ubm_desktop::BlePhy::Le2M),
            "le-coded" => Ok(ubm_desktop::BlePhy::LeCoded),
            _ => Err(fail(DesktopError::new(
                BleErrorCode::ArgumentInvalid,
                BleErrorDomain::Core,
                "dispatch.stage-connection-phy",
            ))),
        };
        radio.set_connection_phy(
            &peer_id,
            ubm_desktop::ObservedConnectionPhy {
                tx_phy: parse(&tx_phy)?,
                rx_phy: parse(&rx_phy)?,
            },
        );
        Ok(())
    }

    /// Stage an observed parameter snapshot and optional later report on
    /// the explicit synthetic radio. Production centrals reject staging.
    #[napi(catch_unwind)]
    pub async fn stage_connection_parameters(
        &self,
        peer_id: String,
        interval_us: u32,
        latency: u32,
        supervision_timeout_us: u32,
        announce: Option<bool>,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-connection-parameters")
            .map_err(to_napi)?;
        let latency = u16::try_from(latency).map_err(|_| {
            to_napi(DispatchError::new(
                BleErrorCode::ArgumentInvalid.as_str(),
                BleErrorDomain::Core.as_str(),
                "dispatch.stage-connection-parameters",
                "latency out of range",
            ))
        })?;
        radio.set_connection_parameters(
            &peer_id,
            ubm_desktop::boundary::ObservedConnectionParameters {
                interval_us,
                latency,
                supervision_timeout_us,
            },
        );
        if announce.unwrap_or(false) {
            radio
                .push_event(RadioEvent::ConnectionParameters {
                    peer_id,
                    interval_us,
                    latency,
                    supervision_timeout_us,
                })
                .map_err(fail)?;
        }
        Ok(())
    }

    #[napi(catch_unwind)]
    pub async fn stage_connection_parameter_failure(
        &self,
        peer_id: String,
        hresult: String,
    ) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-parameter-failure")
            .map_err(to_napi)?;
        let error = DesktopError::new(
            BleErrorCode::PlatformFailure,
            BleErrorDomain::Platform,
            "connection.parameters",
        )
        .with_platform(
            PlatformDetail::new("winrt", "hresult")
                .with_metadata("hresult", PlatformValue::Text(hresult)),
        );
        radio
            .push_event(RadioEvent::ConnectionParameterSourceFailed { peer_id, error })
            .map_err(fail)?;
        Ok(())
    }

    #[napi(catch_unwind)]
    pub async fn stage_connection_parameter_gap(&self, peer_id: String, missed: u32) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-parameter-gap")
            .map_err(to_napi)?;
        radio
            .push_event(RadioEvent::ConnectionParameterGap {
                peer_id,
                missed: u64::from(missed),
            })
            .map_err(fail)?;
        Ok(())
    }

    /// Stage the OS ending the active scan on its own (synthetic only).
    #[napi(catch_unwind)]
    pub async fn stage_scan_terminated(&self, aborted: bool, detail: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.stage-scan-terminated")
            .map_err(to_napi)?;
        radio
            .push_event(RadioEvent::ScanTerminated { aborted, detail })
            .map_err(fail)?;
        Ok(())
    }

    /// Release a parked synthetic radio op (synthetic only).
    #[napi(catch_unwind)]
    pub async fn unblock_radio_op(&self, op: String) -> Result<()> {
        let radio = self
            .central
            .boundary()
            .synthetic("dispatch.unblock-radio-op")
            .map_err(to_napi)?;
        let parsed = fault_op(&op).map_err(to_napi)?;
        radio.unblock_op(parsed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn scan_ingress_lifecycle_dispatches_to_the_synthetic_radio_in_order() {
        let dispatch = DispatchRadio::Synthetic(Box::new(FakeRadio::new()));

        dispatch.arm_scan_ingress(91).await.unwrap();
        dispatch.retire_scan_ingress(91).await.unwrap();
        dispatch.fence_scan_ingress(91).await.unwrap();

        let DispatchRadio::Synthetic(radio) = &dispatch else {
            panic!("synthetic fixture");
        };
        assert_eq!(
            radio.calls(),
            vec![
                "arm_scan_ingress".to_owned(),
                "retire_scan_ingress".to_owned(),
                "fence_scan_ingress".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn parameter_gap_preserves_exact_queued_source_failures_and_discards_values() {
        let central = UbmCentral::open_synthetic("failure-fence".into(), None)
            .await
            .unwrap();
        let (source, receiver) = broadcast::channel(4096);
        *central.connection_parameters.lock().await = receiver;
        for missed in [2, 0] {
            source
                .send(ConnectionParametersEvent {
                    sequence: 1,
                    peer_id: "peer".into(),
                    connection_generation: Some("generation".into()),
                    interval_us: 60_000,
                    latency: 0,
                    supervision_timeout_us: 2_000_000,
                    error: None,
                    missed,
                })
                .unwrap();
        }
        let original = DesktopError::new(
            BleErrorCode::PlatformFailure,
            BleErrorDomain::Platform,
            "original.callback",
        )
        .with_detail("exact cause");
        source
            .send(ConnectionParametersEvent {
                sequence: 3,
                peer_id: "other-peer".into(),
                connection_generation: Some("other-generation".into()),
                interval_us: 0,
                latency: 0,
                supervision_timeout_us: 0,
                error: Some(original.clone()),
                missed: 0,
            })
            .unwrap();
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "lagged"
        );
        let failure = central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failure.kind, "source-failed");
        assert_eq!(failure.peer_id.as_deref(), Some("other-peer"));
        assert_eq!(
            failure.connection_generation.as_deref(),
            Some("other-generation")
        );
        assert_eq!(
            failure.error,
            Some(DispatchError::from(original).wire_message())
        );
        assert!(central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .is_none());
        drop(source);
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "closed"
        );
    }

    #[tokio::test]
    async fn receiver_overrun_preserves_the_retained_source_failure() {
        let central = UbmCentral::open_synthetic("failure-fence".into(), None)
            .await
            .unwrap();
        let (source, receiver) = broadcast::channel(2);
        *central.connection_parameters.lock().await = receiver;
        for missed in [0, 0, 0, 0] {
            source
                .send(ConnectionParametersEvent {
                    sequence: 1,
                    peer_id: "peer".into(),
                    connection_generation: Some("generation".into()),
                    interval_us: 60_000,
                    latency: 0,
                    supervision_timeout_us: 2_000_000,
                    error: None,
                    missed,
                })
                .unwrap();
        }
        let original = DesktopError::new(
            BleErrorCode::PlatformFailure,
            BleErrorDomain::Platform,
            "original.callback",
        )
        .with_detail("exact cause");
        source
            .send(ConnectionParametersEvent {
                sequence: 3,
                peer_id: "other-peer".into(),
                connection_generation: Some("other-generation".into()),
                interval_us: 0,
                latency: 0,
                supervision_timeout_us: 0,
                error: Some(original.clone()),
                missed: 0,
            })
            .unwrap();
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "lagged"
        );
        let failure = central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failure.kind, "source-failed");
        assert_eq!(failure.peer_id.as_deref(), Some("other-peer"));
        assert_eq!(
            failure.connection_generation.as_deref(),
            Some("other-generation")
        );
        assert_eq!(
            failure.error,
            Some(DispatchError::from(original).wire_message())
        );
        assert!(central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .is_none());
        drop(source);
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "closed"
        );
    }

    #[tokio::test]
    async fn control_receiver_gap_discards_retained_parameter_and_readiness_events() {
        let central = UbmCentral::open_synthetic("control-gap".into(), None)
            .await
            .unwrap();
        let (parameters, parameter_receiver) = broadcast::channel(4096);
        let (readiness, readiness_receiver) = broadcast::channel(4096);
        *central.connection_parameters.lock().await = parameter_receiver;
        *central.write_readiness.lock().await = readiness_receiver;
        for sequence in 1..=4097 {
            parameters
                .send(ConnectionParametersEvent {
                    sequence,
                    peer_id: "peer".into(),
                    connection_generation: Some("generation".into()),
                    interval_us: 60_000,
                    latency: 0,
                    supervision_timeout_us: 2_000_000,
                    error: None,
                    missed: 0,
                })
                .unwrap();
            readiness
                .send(WriteReadinessEvent {
                    sequence,
                    peer_id: "peer".into(),
                    connection_generation: Some("generation".into()),
                    ready: false,
                })
                .unwrap();
        }
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "lagged"
        );
        assert_eq!(
            central
                .take_write_readiness_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "lagged"
        );
        assert!(central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .is_none());
        assert!(central
            .take_write_readiness_event()
            .await
            .unwrap()
            .is_none());
        parameters
            .send(ConnectionParametersEvent {
                sequence: 4098,
                peer_id: "peer".into(),
                connection_generation: Some("generation".into()),
                interval_us: 30_000,
                latency: 0,
                supervision_timeout_us: 2_000_000,
                error: None,
                missed: 0,
            })
            .unwrap();
        readiness
            .send(WriteReadinessEvent {
                sequence: 4098,
                peer_id: "peer".into(),
                connection_generation: Some("generation".into()),
                ready: true,
            })
            .unwrap();
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .interval_us,
            Some(30_000)
        );
        assert_eq!(
            central
                .take_write_readiness_event()
                .await
                .unwrap()
                .unwrap()
                .ready,
            Some(true)
        );
        // An upstream gap marker also reconciles: old records behind it must
        // not overwrite the fresh read, while records sent after it survive.
        parameters
            .send(ConnectionParametersEvent {
                sequence: 4099,
                peer_id: "peer".into(),
                connection_generation: Some("generation".into()),
                interval_us: 0,
                latency: 0,
                supervision_timeout_us: 0,
                error: None,
                missed: 2,
            })
            .unwrap();
        parameters
            .send(ConnectionParametersEvent {
                sequence: 4100,
                peer_id: "peer".into(),
                connection_generation: Some("generation".into()),
                interval_us: 60_000,
                latency: 0,
                supervision_timeout_us: 2_000_000,
                error: None,
                missed: 0,
            })
            .unwrap();
        assert_eq!(
            central
                .take_connection_parameter_event()
                .await
                .unwrap()
                .unwrap()
                .kind,
            "lagged"
        );
        assert!(central
            .take_connection_parameter_event()
            .await
            .unwrap()
            .is_none());
        central.close().await.unwrap();
    }

    #[tokio::test]
    async fn phy_dispatch_uses_both_observed_directions_from_the_inner_radio() {
        let radio = FakeRadio::new();
        let measured = ubm_desktop::ObservedConnectionPhy {
            tx_phy: ubm_desktop::BlePhy::Le2M,
            rx_phy: ubm_desktop::BlePhy::LeCoded,
        };
        radio.set_connection_phy("peer", measured);
        let dispatch = DispatchRadio::Synthetic(Box::new(radio));
        assert_eq!(dispatch.connection_phy("peer").await.unwrap(), measured);
        assert!(dispatch.connection_phy("missing").await.is_err());
        assert_eq!(
            dispatch.connection_phy_capability_limitation().unwrap(),
            None
        );
    }

    /// A missing forward would fall back to the default, the admission
    /// limit, and report BlueZ's unobserved 512-byte command bound again.
    #[tokio::test]
    async fn observed_write_limit_dispatch_uses_the_inner_radio_answer() {
        let radio = FakeRadio::new();
        radio.set_write_limits(
            "peer",
            WriteLimits {
                with_response: ubm_desktop::ATT_MAX_ATTRIBUTE_VALUE,
                without_response: ubm_desktop::ATT_MAX_ATTRIBUTE_VALUE,
            },
        );
        radio.withhold_observed_write_limit("peer", false);
        let dispatch = DispatchRadio::Synthetic(Box::new(radio));
        let withheld = dispatch
            .observed_write_limit("peer", false)
            .await
            .expect_err("the inner radio withholds the command limit");
        assert_eq!(withheld.code_str(), "capability.unavailable");
        assert_eq!(
            dispatch.observed_write_limit("peer", true).await.unwrap(),
            ubm_desktop::ATT_MAX_ATTRIBUTE_VALUE
        );
    }

    #[tokio::test]
    async fn connection_parameters_dispatch_uses_the_inner_radio_answer() {
        let radio = FakeRadio::new();
        let measured = ubm_desktop::boundary::ObservedConnectionParameters {
            interval_us: 30_000,
            latency: 4,
            supervision_timeout_us: 2_000_000,
        };
        radio.set_connection_parameters("peer", measured);
        let dispatch = DispatchRadio::Synthetic(Box::new(radio));
        assert_eq!(
            dispatch.connection_parameters("peer").await.unwrap(),
            measured
        );
        assert!(dispatch.connection_parameters("other").await.is_err());
    }

    #[tokio::test]
    async fn priority_dispatch_reaches_the_synthetic_radio_for_every_preset() {
        use ubm_desktop::boundary::ConnectionPriority;
        let dispatch = DispatchRadio::Synthetic(Box::new(FakeRadio::new()));
        for priority in [
            ConnectionPriority::Balanced,
            ConnectionPriority::HighThroughput,
            ConnectionPriority::LowPower,
        ] {
            assert!(dispatch.request_priority("peer", priority).await.unwrap());
        }
        let DispatchRadio::Synthetic(radio) = &dispatch else {
            panic!("synthetic fixture");
        };
        assert_eq!(
            radio.priority_requests(),
            vec![
                ("peer".to_owned(), ConnectionPriority::Balanced),
                ("peer".to_owned(), ConnectionPriority::HighThroughput),
                ("peer".to_owned(), ConnectionPriority::LowPower),
            ]
        );
    }

    #[tokio::test]
    async fn disconnect_dispatch_preserves_and_consumes_own_native_observation() {
        let radio = FakeRadio::new();
        let platform = PlatformDetail::new("bluez-mgmt", "2");
        radio.set_disconnect_observation("peer", platform.clone());
        let dispatch = DispatchRadio::Synthetic(Box::new(radio));
        let observation = dispatch.disconnect_with_observation("peer").await.unwrap();
        assert_eq!(observation.platform, Some(platform));
        assert_eq!(
            dispatch.disconnect_with_observation("peer").await.unwrap(),
            observation
        );
        dispatch.consume_disconnect_observation("peer", &observation);
        assert_eq!(
            dispatch
                .disconnect_with_observation("peer")
                .await
                .unwrap()
                .platform,
            None
        );
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_physical_loss_admission_forwards_exact_generation() {
        let radio = Box::new(FakeRadio::new());
        radio.set_physical_generation("peer", 7);
        let dispatch = DispatchRadio::Synthetic(radio);
        assert!(!dispatch.accept_physical_loss("peer", 6, 1).await);
        assert!(!dispatch.accept_physical_loss("other-peer", 7, 1).await);
        assert!(dispatch.accept_physical_loss("peer", 7, 1).await);
        assert!(!dispatch.accept_physical_loss("peer", 7, 1).await);
        dispatch
            .synthetic("dispatch.test")
            .unwrap()
            .set_physical_generation("peer", 8);
        assert!(!dispatch.accept_physical_loss("peer", 7, 1).await);
        assert!(dispatch.accept_physical_loss("peer", 8, 8).await);
    }

    #[test]
    fn source_observation_overflow_is_a_host_reset() {
        assert_eq!(
            lifecycle_kind_wire(LifecycleKind::HostReset),
            ("host-reset", None)
        );
        assert_eq!(
            parse_loss_cause("source-observation-overflow").unwrap(),
            AdapterLossCause::SourceObservationOverflow
        );
    }

    #[test]
    fn lifecycle_projection_preserves_platform_detail_without_changing_the_public_kind() {
        let platform = PlatformDetail::new("bluez-mgmt", "1")
            .with_metadata("disconnectReason", PlatformValue::Int(1))
            .with_metadata("wideProof", PlatformValue::Int(i64::MAX));
        let projected = lifecycle_event_wire(ubm_desktop::LifecycleEvent {
            sequence: 7,
            peer_id: "peer".into(),
            peer_key: "key".into(),
            connection_generation: Some("generation".into()),
            database_generation: None,
            kind: LifecycleKind::LinkLost,
            platform: Some(platform),
        })
        .unwrap();
        assert_eq!(projected.kind, "link-lost");
        assert_eq!(
            projected.connection_generation.as_deref(),
            Some("generation")
        );
        let detail: serde_json::Value =
            serde_json::from_str(projected.platform.as_deref().unwrap()).unwrap();
        assert_eq!(detail["domain"], "bluez-mgmt");
        assert_eq!(detail["code"], "1");
        assert_eq!(detail["metadata"]["disconnectReason"], 1);
        assert_eq!(detail["metadata"]["wideProof"], i64::MAX.to_string());
    }
    use ubm_desktop::{CharacteristicSnapshot, DescriptorSnapshot};

    use super::*;

    #[test]
    fn terminal_scope_utf16_json_matches_the_shared_mixed_fixture() {
        let pack = |fields: [&[u16]; 4]| {
            let mut bytes = Vec::new();
            for field in fields {
                bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
            }
            for field in fields {
                for unit in field {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
            }
            bytes
        };
        let binding = TerminalEvidenceBinding {
            scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: "scan".into(),
                manager_id: "\u{fffd}x\u{fffd}".into(),
                operation_id: "😀".into(),
                incarnation: "1".into(),
                scope_utf16le: Some(pack([
                    &[0x0073, 0x0063, 0x0061, 0x006e],
                    &[0xd800, 0x0078, 0xdc00],
                    &[0xd83d, 0xde00],
                    &[0x0031],
                ])),
            },
            reservation_id: "test-reservation".into(),
            recipient: None,
            terminal_operation: None,
        };
        assert_eq!(
            canonical_scope_json_string(&binding, 1, &binding.scope.manager_id),
            "\"\\ud800x\\udc00\""
        );
        assert_eq!(
            canonical_scope_json_string(&binding, 2, &binding.scope.operation_id),
            "\"😀\""
        );
    }

    #[tokio::test]
    async fn runtime_capability_rows_preserve_instance_refusal_not_static_platform_truth() {
        let normal = UbmCentral::open_synthetic("capability-normal".into(), None)
            .await
            .unwrap();
        let rows = normal.runtime_capability_states().await;
        assert_eq!(
            rows.iter()
                .find(|row| row.id == "connection:direct")
                .unwrap()
                .state,
            "limited"
        );
        normal.close().await.unwrap();
        fn register(
            core: &mut ubm_core::central::Central,
            state: ubm_core::central::CapabilityState,
        ) -> std::result::Result<(), CoreError> {
            ubm_desktop::register_desktop_capabilities(core)?;
            core.register_capability(ubm_core::central::CapabilityDescriptor::new(
                "connection:direct",
                state,
                &[("availability", 0)],
                &["instance-authority-refused"],
                "test",
                ubm_core::central::EvidenceLevel::Blocked,
                "test",
                "test",
                &["test"],
            )?)
        }
        use ubm_core::central::CapabilityState;
        for state in [
            CapabilityState::Supported,
            CapabilityState::Limited,
            CapabilityState::Unavailable,
            CapabilityState::Unsupported,
        ] {
            let mut profile = CentralProfile::desktop("capability-instance");
            profile.register_capabilities = match state {
                CapabilityState::Supported => |core| register(core, CapabilityState::Supported),
                CapabilityState::Limited => |core| register(core, CapabilityState::Limited),
                CapabilityState::Unavailable => |core| register(core, CapabilityState::Unavailable),
                CapabilityState::Unsupported => |core| register(core, CapabilityState::Unsupported),
            };
            let central = DesktopCentral::open_with(
                DispatchRadio::Synthetic(Box::new(FakeRadio::new())),
                profile,
            )
            .await
            .unwrap();
            let central = UbmCentral::from_central(
                central,
                Arc::new(EventWaker::default()),
                ScanTerminalRetention::default(),
                None,
            );
            let rows = central.runtime_capability_states().await;
            let direct = rows
                .iter()
                .find(|row| row.id == "connection:direct")
                .unwrap();
            assert_eq!(direct.state, state.as_str());
            assert_eq!(
                direct.limitation.as_deref(),
                Some("instance-authority-refused")
            );
            central.close().await.unwrap();
        }
    }

    #[test]
    fn bluez_connection_policy_is_explicit_and_fail_closed() {
        assert!(parse_connection_policy(None, "bluez").unwrap().is_none());
        let policy = ConnectionPolicyOptions {
            mode: "le-bearer".into(),
            daemon_unique_owner: ":1.42".into(),
        };
        assert!(
            matches!(parse_connection_policy(Some(policy), "bluez").unwrap(),
            Some(ubm_desktop::boundary::BluezConnectionPolicy::LeBearer { daemon_unique_owner }) if daemon_unique_owner == ":1.42")
        );
        for (mode, owner, platform) in [
            ("legacy-device-wide", ":1.42", "bluez"),
            ("le-bearer", "org.bluez", "bluez"),
            ("le-bearer", ":1.42\n", "bluez"),
            ("le-bearer", ":1..42", "bluez"),
            ("le-bearer", ":1.é", "bluez"),
            ("le-bearer", ":1.42", "corebluetooth"),
            ("le-bearer", ":1.42", "winrt"),
        ] {
            let error = parse_connection_policy(
                Some(ConnectionPolicyOptions {
                    mode: mode.into(),
                    daemon_unique_owner: owner.into(),
                }),
                platform,
            )
            .unwrap_err();
            assert_eq!(error.code, BleErrorCode::ArgumentInvalid.as_str());
        }
    }

    #[test]
    fn half_open_shutdown_receipt_preserves_the_native_failure() {
        let error = ubm_desktop::DesktopError::new(
            BleErrorCode::PlatformFailure,
            BleErrorDomain::Connection,
            "radio.disconnect.compensation",
        )
        .with_platform(
            ubm_desktop::PlatformDetail::new("android", "133").with_message("disconnect refused"),
        );
        let report = ubm_desktop::ShutdownReport {
            record: Ok(ubm_core::ownership::CleanupRecord::new(
                None,
                CleanupState::Released,
                vec![],
            )
            .unwrap()),
            radio_close_failures: vec![],
            transport_close_failures: vec![],
            peer_failure_recovery_debts: vec![],
            half_open_close_failures: vec![error.clone()],
            destroy_steps: 1,
            scan_stop_failure: None,
        };
        let receipt = close_report_info(&report);
        assert_eq!(receipt.state, "release-failed");
        assert_eq!(receipt.failures.len(), 1);
        assert_eq!(receipt.failures[0].resource_kind, "connection");
        assert_eq!(
            receipt.failures[0].error,
            DispatchError::from(error).wire_message()
        );
        let retry = ubm_desktop::ShutdownReport {
            half_open_close_failures: vec![],
            ..report
        };
        assert_eq!(close_report_info(&retry).state, "released");
        let unrelated = ubm_desktop::ShutdownReport {
            record: Ok(ubm_core::ownership::CleanupRecord::new(
                None,
                CleanupState::ReleaseFailed,
                vec![ubm_core::ownership::CleanupFailure::new(
                    "subscription".into(),
                    BleErrorCode::GattSubscribeFailed,
                )
                .unwrap()],
            )
            .unwrap()),
            ..retry
        };
        let receipt = close_report_info(&unrelated);
        assert_eq!(receipt.state, "release-failed");
        assert_eq!(receipt.failures.len(), 1);
        assert_eq!(receipt.failures[0].resource_kind, "subscription");
        assert!(receipt.failures[0]
            .error
            .starts_with("gatt.subscribe-failed|cleanup|"));
    }

    #[tokio::test]
    async fn dispatch_forwards_transport_cleanup_failure_and_retry() {
        let fake = FakeRadio::new();
        fake.fail_next(
            ubm_desktop::boundary::FaultOp::FinishClose,
            "transport refusal",
        );
        let radio = DispatchRadio::Synthetic(Box::new(fake));
        let failures = radio.finish_close().await;
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].detail(), Some("transport refusal"));
        assert!(radio.finish_close().await.is_empty());
        match radio {
            DispatchRadio::Synthetic(fake) => assert_eq!(
                fake.calls()
                    .iter()
                    .filter(|call| *call == "finish_close")
                    .count(),
                2
            ),
            DispatchRadio::Radio(_) => unreachable!("synthetic fixture"),
        }
    }

    #[tokio::test]
    async fn close_retries_half_open_cleanup_without_losing_its_native_cause() {
        let central = UbmCentral::open_synthetic("half-open-close".into(), None)
            .await
            .unwrap();
        let radio = central.central.boundary().synthetic("test").unwrap();
        radio.fail_next(ubm_desktop::FaultOp::Connect, "connect refused");
        radio.fail_next(ubm_desktop::FaultOp::Disconnect, "compensation refused");
        assert!(central
            .central
            .connect("half-open", "owner", OpControl::unbounded())
            .await
            .is_err());
        let platform = ubm_desktop::PlatformDetail::new("android", "133").with_message("refused");
        radio.fail_next_with_platform(
            ubm_desktop::FaultOp::Disconnect,
            "retry refused",
            platform.clone(),
        );
        let first = central.close().await.unwrap();
        assert_eq!(first.state, "release-failed");
        assert_eq!(first.failures.len(), 1);
        assert_eq!(first.failures[0].resource_kind, "connection");
        let expected = ubm_desktop::DesktopError::new(
            BleErrorCode::ConnectionLost,
            BleErrorDomain::Connection,
            "connection.disconnect",
        )
        .with_detail("retry refused")
        .with_platform(platform);
        assert_eq!(
            first.failures[0].error,
            DispatchError::from(expected).wire_message()
        );
        let retry = central.close().await.unwrap();
        assert_eq!(retry.state, "released");
        assert!(retry.failures.is_empty());
    }

    #[tokio::test]
    async fn close_releases_terminal_evidence_while_the_napi_wrapper_remains_live() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-dispatch-terminal-close-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("terminal-evidence-v1.sqlite");
        let ledger = Arc::new(
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger::open(&path, 1024)
                .unwrap(),
        );
        let retention = ScanTerminalRetention::new(Some(Arc::clone(&ledger)));
        let waker = Arc::new(EventWaker::default());
        let mut profile = CentralProfile::desktop("terminal-close");
        profile.observer = Some(EventWaker::observer_with_scan_terminal_retention(
            &waker, &retention,
        ));
        let central = DesktopCentral::open_with(
            DispatchRadio::Synthetic(Box::new(FakeRadio::new())),
            profile,
        )
        .await
        .unwrap();
        let central =
            UbmCentral::from_central(central, waker, retention, Some(Arc::clone(&ledger)));
        let weak = Arc::downgrade(&ledger);
        drop(ledger);

        assert_eq!(central.close().await.unwrap().state, "released");
        assert!(central.terminal_evidence().is_none());
        assert!(weak.upgrade().is_none());

        // The wrapper remains addressable after `close`, but a subsequent
        // trusted host can reopen the durable bytes without retaining its
        // predecessor's SQLite connection.
        drop(
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceLedger::open(&path, 1024)
                .unwrap(),
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn trusted_recording_controls_use_shared_persisted_cursor() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-recording-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let journal = ubm_desktop::continuation_journal::ContinuationJournal::open(
            &directory.join("sample.sqlite"),
            "sample",
            &serde_json::json!({}),
            ubm_desktop::continuation_journal::JournalQuota {
                max_bytes: 1 << 20,
                max_records: 10,
            },
        )
        .unwrap();
        journal
            .append(
                &serde_json::json!({"epoch":"a"}),
                &serde_json::json!({"value":1}),
            )
            .unwrap();
        drop(journal);
        let central = UbmCentral::open_synthetic("recording-controls".into(), None)
            .await
            .unwrap();
        let offline = crate::recording::ContinuationRecordingStore::new();
        offline
            .configure_directory_trusted(directory.to_string_lossy().into_owned())
            .await
            .unwrap();
        let offline_status: serde_json::Value =
            serde_json::from_str(&offline.status("sample".into()).await.unwrap()).unwrap();
        assert_eq!(offline_status["value"]["records"], 1);
        let configured = central
            .continuation_configure_recording_directory(directory.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert!(configured.contains("configured"));
        let batch: serde_json::Value = serde_json::from_str(
            &central
                .continuation_recording_prepare("sample".into(), 1, 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(batch["value"]["records"][0]["record"]["value"], 1);
        let token = batch["value"]["token"].as_str().unwrap().to_owned();
        assert_eq!(
            central
                .continuation_recording_acknowledge("sample".into(), token.clone())
                .await
                .unwrap(),
            central
                .continuation_recording_acknowledge("sample".into(), token)
                .await
                .unwrap()
        );
        let status: serde_json::Value = serde_json::from_str(
            &central
                .continuation_recording_status("sample".into())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status["value"]["records"], 0);
        central
            .continuation_recording_stop("sample".into())
            .await
            .unwrap();
        let cleared: serde_json::Value = serde_json::from_str(
            &central
                .continuation_recording_clear("sample".into())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cleared["value"]["cleared"], true);
        let invalid: serde_json::Value = serde_json::from_str(
            &central
                .continuation_recording_status("../sample".into())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(invalid["error"]["code"], "argument.invalid");
    }

    // N-API symbol stubs for `cargo test`: no Node runtime links the unit
    // test binary, so the handful of N-API symbols the compiled binding
    // references must resolve to something. The dispatch tests never invoke
    // an N-API function (Vec-backed `Buffer`s, constructed-never-thrown
    // errors, direct async calls), so every stub panics: a call is a test
    // bug, loud by construction. If a future binding change references a
    // new symbol, the test link fails naming it — stub it here the same way.
    #[no_mangle]
    pub extern "C" fn napi_create_error(
        _env: *mut std::ffi::c_void,
        _code: *mut std::ffi::c_void,
        _msg: *mut std::ffi::c_void,
        _result: *mut *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_create_error");
    }

    #[no_mangle]
    pub extern "C" fn napi_throw(
        _env: *mut std::ffi::c_void,
        _error: *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_throw");
    }

    #[no_mangle]
    pub extern "C" fn napi_is_exception_pending(
        _env: *mut std::ffi::c_void,
        _result: *mut bool,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_is_exception_pending");
    }

    #[no_mangle]
    pub extern "C" fn napi_get_and_clear_last_exception(
        _env: *mut std::ffi::c_void,
        _result: *mut *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_get_and_clear_last_exception");
    }

    #[no_mangle]
    pub extern "C" fn napi_call_threadsafe_function(
        _func: *mut std::ffi::c_void,
        _data: *mut std::ffi::c_void,
        _is_blocking: i32,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_call_threadsafe_function");
    }

    #[no_mangle]
    pub extern "C" fn napi_reference_unref(
        _env: *mut std::ffi::c_void,
        _ref: *mut std::ffi::c_void,
        _result: *mut u32,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_reference_unref");
    }

    #[no_mangle]
    pub extern "C" fn napi_delete_reference(
        _env: *mut std::ffi::c_void,
        _ref: *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_delete_reference");
    }

    #[no_mangle]
    pub extern "C" fn napi_get_reference_value(
        _env: *mut std::ffi::c_void,
        _ref: *mut std::ffi::c_void,
        _result: *mut *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_get_reference_value");
    }

    #[no_mangle]
    pub extern "C" fn napi_is_error(
        _env: *mut std::ffi::c_void,
        _value: *mut std::ffi::c_void,
        _result: *mut bool,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_is_error");
    }

    #[no_mangle]
    pub extern "C" fn napi_create_string_utf8(
        _env: *mut std::ffi::c_void,
        _str: *const std::ffi::c_char,
        _length: usize,
        _result: *mut *mut std::ffi::c_void,
    ) -> i32 {
        panic!("napi stub invoked in unit test: napi_create_string_utf8");
    }

    const HRM_SERVICE: &str = "0000180d-0000-1000-8000-00805f9b34fb";
    const HRM_MEASUREMENT: &str = "00002a37-0000-1000-8000-00805f9b34fb";

    #[test]
    fn dispatch_error_wire_form_is_frozen() {
        let error = DispatchError::new("gatt.read-failed", "gatt", "dispatch.read", "os-eio");
        assert_eq!(
            error.wire_message(),
            "gatt.read-failed|gatt|dispatch.read|never|||os-eio"
        );
    }

    #[test]
    fn desktop_error_identity_passes_through_verbatim() {
        let error = DispatchError::from(DesktopError::new(
            BleErrorCode::PeerNotFound,
            BleErrorDomain::Connection,
            "peer.known",
        ));
        assert_eq!(
            error.wire_message(),
            "peer.not-found|connection|peer.known|never|||"
        );
    }

    #[test]
    fn platform_detail_crosses_the_wire_as_one_pipe_free_json_field() {
        let error = DispatchError::from(
            DesktopError::new(
                BleErrorCode::GattReadFailed,
                BleErrorDomain::Gatt,
                "gatt.read",
            )
            .with_detail("a|b")
            .with_platform(
                PlatformDetail::new("winrt", "unreachable")
                    .with_message("GATT \"x\" | y")
                    .with_metadata("hresult", PlatformValue::Text("0x80650002".to_owned()))
                    .with_metadata("gattStatus", PlatformValue::Text("unreachable".to_owned()))
                    .with_metadata("attStatus", PlatformValue::Int(5))
                    .with_metadata("huge", PlatformValue::Int(i64::MAX))
                    .with_metadata("bonded", PlatformValue::Bool(false)),
            ),
        );
        assert_eq!(
            error.wire_message(),
            "gatt.read-failed|gatt|gatt.read|never||{\"domain\":\"winrt\",\"code\":\"unreachable\",\"message\":\"GATT \\\"x\\\" \\u007c y\",\"metadata\":{\"attStatus\":5,\"bonded\":false,\"gattStatus\":\"unreachable\",\"hresult\":\"0x80650002\",\"huge\":\"9223372036854775807\"}}|a|b"
        );
    }

    #[test]
    fn write_mode_defaults_and_rejects_loudly() {
        assert_eq!(write_mode(None).expect("default"), "with-response");
        assert_eq!(
            write_mode(Some("without-response")).expect("writes"),
            "without-response"
        );
        let error = write_mode(Some("long-write")).expect_err("unknown mode");
        assert!(error.wire_message().starts_with("argument.invalid|core|"));
    }

    #[test]
    fn fault_op_parses_every_gate_and_rejects_loudly() {
        for name in [
            "start-scan",
            "stop-scan",
            "connect",
            "disconnect",
            "discover",
            "read",
            "write",
            "write-readiness",
            "subscribe",
            "unsubscribe",
            "mtu",
            "adapter-name",
            "rssi",
            "adapter-state",
            "security-state",
            "pair",
            "cancel-pairing",
            "unpair",
        ] {
            assert!(fault_op(name).is_ok(), "{name}");
        }
        let error = fault_op("launch").expect_err("unknown op");
        assert!(error.wire_message().starts_with("argument.invalid|core|"));
    }

    #[test]
    fn selector_rejects_malformed_uuids() {
        let input = SelectorInput {
            service_uuid: "not-a-uuid".to_owned(),
            service_occurrence: None,
            characteristic_uuid: None,
            characteristic_occurrence: None,
            descriptor_uuid: None,
            descriptor_occurrence: None,
        };
        let error = selector_of(&input).expect_err("malformed uuid");
        assert!(error.wire_message().starts_with("argument.invalid|"));
    }

    #[test]
    fn advertisement_mapping_preserves_nulls_and_bytes() {
        let snapshot = PeerSnapshot {
            id: "peer-1".to_owned(),
            address: None,
            service_uuids: Vec::new(),
            rssi: None,
            local_name: Some(String::new()),
            manufacturer_data: vec![ManufacturerData {
                company_id: 107,
                payload: vec![0x02, 0x15],
            }],
            service_data: Vec::new(),
            tx_power_level: Some(-4),
            extras: AdvertisementExtras {
                capture_timestamp_ms: None,
                cached_name: None,
                address_type: None,
                solicited_service_uuids: Some(vec![HRM_SERVICE.to_owned()]),
                overflow_service_uuids: None,
                connectable: Some(true),
                appearance: None,
                raw_record: None,
                source: ObservationSource::Advertisement,
            },
        };
        let info = advertisement_info(&snapshot);
        assert_eq!(info.peer_id, "peer-1");
        assert_eq!(info.address, None);
        assert!(matches!(info.address_type, Either::B(Null)));
        assert_eq!(info.rssi, None);
        assert_eq!(info.local_name, Some(String::new()));
        assert!(info.service_uuids.is_empty());
        assert_eq!(info.manufacturer_data.len(), 1);
        assert_eq!(info.manufacturer_data[0].company_id, 107);
        assert_eq!(
            info.manufacturer_data[0].payload.as_ref(),
            &[0x02u8, 0x15][..]
        );
        assert_eq!(info.tx_power, Some(-4));
        assert_eq!(
            info.solicited_service_uuids,
            Some(vec![HRM_SERVICE.to_owned()])
        );
        assert_eq!(
            info.overflow_service_uuids, None,
            "not carried stays null, never []"
        );
        assert_eq!(info.connectable, Some(true));
    }

    #[test]
    fn staged_snapshot_validates_ranges() {
        let input = StageAdvertisementInput {
            address_type: None,
            peer_id: "peer-1".to_owned(),
            address: None,
            rssi: Some(100_000),
            local_name: None,
            service_uuids: None,
            manufacturer_data: None,
            service_data: None,
            tx_power: None,
            solicited_service_uuids: None,
            overflow_service_uuids: None,
            connectable: None,
            source: None,
        };
        let error = staged_snapshot(&input).expect_err("rssi range");
        assert!(error.wire_message().starts_with("argument.invalid|"));
    }

    fn selector_input() -> SelectorInput {
        SelectorInput {
            service_uuid: HRM_SERVICE.to_owned(),
            service_occurrence: Some(0),
            characteristic_uuid: Some(HRM_MEASUREMENT.to_owned()),
            characteristic_occurrence: Some(0),
            descriptor_uuid: None,
            descriptor_occurrence: None,
        }
    }

    #[tokio::test]
    async fn poisoned_recording_session_registry_retains_failure_and_cleanup() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let directory = std::env::temp_dir().join(format!(
            "ubm-session-poison-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let central = Arc::new(connected_synthetic("session-poison").await);
        central
            .continuation_configure_recording_directory(directory.to_string_lossy().into_owned())
            .await
            .unwrap();
        central
            .stage_services("peer-1".into(), hrm_services())
            .await
            .unwrap();
        central.discover(lease(Some(5000))).await.unwrap();
        let peer = central
            .peer_records()
            .await
            .unwrap()
            .into_iter()
            .find(|peer| peer.peer_id == "peer-1")
            .unwrap();
        let handle = central.reserve_ordered_recording_start().unwrap();
        let make_options = || OrderedRecordingStartOptions {
            start_handle: handle.clone(),
            wire_version: 5,
            metadata_version: Some(2),
            recording_id: "poisoned".into(),
            recording_max_bytes: 1048576,
            recording_max_records: 4,
            peer_id: "peer-1".into(),
            lease: "lease-a".into(),
            connection_generation: peer.connection_generation.clone().unwrap(),
            database_generation: peer.database_generation.clone().unwrap(),
            members: vec![OrderedRecordingMemberInput {
                member_id: "0".into(),
                public_member_id: "heart".into(),
                selector: selector_input(),
                delivery_mode: None,
                preferred_delivery_mode: None,
            }],
            max_items: 8,
            max_bytes: 1024,
            max_controls: 4,
            timeout_ms: Some(5000),
            ticket: None,
        };
        let sessions = Arc::clone(&central.recording_reclaim_sessions);
        assert!(std::thread::spawn(move || {
            let mut guard = sessions.lock().unwrap();
            guard.insert(("poisoned".into(), "stale-lease".into()));
            guard.insert(("other".into(), "other-lease".into()));
            panic!("poison session registry");
        })
        .join()
        .is_err());
        // Discard the first response, then use only public dispatch status and retry.
        let caller = Arc::clone(&central);
        let options = make_options();
        tokio::spawn(async move {
            let _ = caller.start_ordered_recording(options).await;
        })
        .await
        .unwrap();
        let status: serde_json::Value = serde_json::from_str(
            &central
                .ordered_recording_start_status(handle.clone())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status["state"], "result");
        let failure = &status["result"];
        assert_eq!(failure["kind"], "owner-failed");
        assert_eq!(failure["recordingId"], "poisoned");
        assert_eq!(failure["error"]["kind"], "source");
        assert_eq!(
            failure["error"]["source"]["code"],
            "lifecycle.invalid-state"
        );
        assert_eq!(failure["error"]["source"]["domain"], "cleanup");
        assert_eq!(
            failure["error"]["source"]["operation"],
            "dispatch.ordered-recording.session"
        );
        assert_eq!(
            failure["error"]["source"]["detail"],
            "recording session registry interrupted"
        );
        let calls = central.staged_radio_calls().await.unwrap();
        let retry: serde_json::Value = serde_json::from_str(
            &central
                .start_ordered_recording(make_options())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&retry, failure);
        assert_eq!(central.staged_radio_calls().await.unwrap(), calls);
        assert!(central
            .issue_ordered_recording_recovery(handle.clone())
            .await
            .is_err());
        let marker = central
            .reserve_recording_marker_write(RecordingMarkerGroupOptions {
                wire_version: 2,
                recording_id: "poisoned".into(),
                peer_id: "peer-1".into(),
                lease: "lease-a".into(),
                reservation_key: "marker".into(),
            })
            .await
            .unwrap_err();
        assert!(marker
            .reason
            .starts_with("lifecycle.invalid-state|cleanup|dispatch.recording-marker.session|"));
        let owner = central
            .continuation
            .engine
            .recording_registry()
            .ordered_owner("poisoned", &central.central)
            .unwrap()
            .unwrap();
        let slot = {
            central
                .ordered_recording_starts
                .lock()
                .unwrap()
                .get(&handle.parse::<u64>().unwrap())
                .cloned()
                .unwrap()
        };
        assert!(Arc::ptr_eq(
            &owner,
            slot.lock().await.owner.as_ref().unwrap()
        ));
        assert_eq!(
            owner.collection_id().to_string(),
            failure["collectionId"].as_str().unwrap()
        );
        assert_eq!(owner.start_status()["receipt"]["state"], "active");
        let store = central.continuation_recording_store();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let stopped: serde_json::Value =
                    serde_json::from_str(&store.stop_ordered("poisoned".into()).await.unwrap())
                        .unwrap();
                if stopped["value"]["recording"]["state"] == "finished" {
                    assert_eq!(stopped["value"]["hostCleanup"]["state"], "released");
                    break;
                }
                let page: serde_json::Value = serde_json::from_str(
                    &store.prepare("poisoned".into(), 16, 4096).await.unwrap(),
                )
                .unwrap();
                if let Some(token) = page["value"]["token"].as_str() {
                    store
                        .acknowledge("poisoned".into(), token.into())
                        .await
                        .unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owner must remain reachable for cleanup");
        central
            .retire_ordered_recording_start(handle)
            .await
            .unwrap();
        central
            .forget_ordered_recording_session("poisoned".into())
            .unwrap();
        {
            let bindings = central
                .recording_reclaim_sessions
                .lock()
                .unwrap_err()
                .into_inner();
            assert!(!bindings.iter().any(|(id, _)| id == "poisoned"));
            assert!(bindings.contains(&("other".into(), "other-lease".into())));
        }
        let registry = central.continuation.engine.recording_registry();
        assert_eq!(central.close().await.unwrap().state, "released");
        drop(owner);
        drop(slot);
        drop(store);
        registry
            .release_idle_after_host_shutdown()
            .expect("release idle fixture journal");
        drop(registry);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn ordered_recording_worker_panic_retains_status_and_owner() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let directory = std::env::temp_dir().join(format!(
            "ubm-start-panic-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let central = Arc::new(
            UbmCentral::open_synthetic("start-panic".into(), None)
                .await
                .unwrap(),
        );
        central
            .continuation_configure_recording_directory(directory.to_string_lossy().into_owned())
            .await
            .unwrap();
        for phase in [1, 2] {
            let handle = central.reserve_ordered_recording_start().unwrap();
            central
                .ordered_recording_start_panic
                .store(phase, Ordering::SeqCst);
            let recording_id = format!("panic-{phase}");
            let make_options = || OrderedRecordingStartOptions {
                start_handle: handle.clone(),
                wire_version: 5,
                metadata_version: Some(2),
                recording_id: recording_id.clone(),
                recording_max_bytes: 1048576,
                recording_max_records: 4,
                peer_id: "peer".into(),
                lease: "lease".into(),
                connection_generation: "connection".into(),
                database_generation: "database".into(),
                members: vec![OrderedRecordingMemberInput {
                    member_id: "0".into(),
                    public_member_id: "heart".into(),
                    selector: SelectorInput {
                        service_uuid: HRM_SERVICE.into(),
                        service_occurrence: Some(0),
                        characteristic_uuid: Some(HRM_MEASUREMENT.into()),
                        characteristic_occurrence: Some(0),
                        descriptor_uuid: None,
                        descriptor_occurrence: None,
                    },
                    delivery_mode: None,
                    preferred_delivery_mode: None,
                }],
                max_items: 8,
                max_bytes: 1024,
                max_controls: 4,
                timeout_ms: Some(5000),
                ticket: None,
            };
            let options = make_options();
            let caller = Arc::clone(&central);
            let waiter = tokio::spawn(async move { caller.start_ordered_recording(options).await });
            if phase == 2 {
                while central.ordered_recording_start_panic.load(Ordering::SeqCst) != 0 {
                    tokio::task::yield_now().await;
                }
                waiter.abort();
            } else {
                assert!(waiter.await.unwrap().is_err());
            }
            let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let status: serde_json::Value = serde_json::from_str(
                        &central
                            .ordered_recording_start_status(handle.clone())
                            .unwrap(),
                    )
                    .unwrap();
                    if status["state"] == "failed" {
                        break status;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("detached failure must remain observable");
            assert_eq!(status["receipt"], serde_json::Value::Null);
            // A lost failure response cannot authorize redispatch under this handle.
            assert!(central
                .start_ordered_recording(make_options())
                .await
                .is_err());
            let replay: serde_json::Value = serde_json::from_str(
                &central
                    .ordered_recording_start_status(handle.clone())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(replay, status);
            let owner = central
                .continuation
                .engine
                .recording_registry()
                .ordered_owner(&recording_id, &central.central)
                .unwrap();
            assert_eq!(owner.is_some(), phase == 2);
            if owner.is_some() {
                let _ = central
                    .continuation
                    .engine
                    .recording_registry()
                    .stop_ordered_receipt(&recording_id)
                    .await;
            }
            central
                .retire_ordered_recording_start(handle)
                .await
                .unwrap();
        }
        let _ = central.close().await;
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn staged_service_graph_preserves_explicit_null_as_unknown() {
        let mut services = hrm_services();
        services[0].primary = Some(Either::B(Null));
        services[0].included_services = Some(Either::B(Null));
        let graph = staged_services(&services);
        assert_eq!(graph[0].primary, None);
        assert_eq!(graph[0].included_services, None);
        services[0].primary = Some(Either::A(false));
        services[0].included_services = Some(Either::A(Vec::new()));
        let graph = staged_services(&services);
        assert_eq!(graph[0].primary, Some(false));
        assert_eq!(graph[0].included_services, Some(Vec::new()));
    }

    fn hrm_services() -> Vec<StageService> {
        vec![StageService {
            primary: Some(Either::A(true)),
            included_services: Some(Either::A(Vec::new())),
            uuid: HRM_SERVICE.to_owned(),
            occurrence: 0,
            characteristics: vec![StageCharacteristic {
                uuid: HRM_MEASUREMENT.to_owned(),
                occurrence: 0,
                properties: StageProperties {
                    read: true,
                    write: false,
                    write_without_response: false,
                    notify: true,
                    indicate: false,
                },
                descriptors: vec![StageDescriptor {
                    uuid: "00002901-0000-1000-8000-00805f9b34fb".to_owned(),
                    occurrence: 0,
                }],
            }],
        }]
    }

    #[test]
    fn dispatch_radio_forwards_the_unflagged_subscribe_answer() {
        for answers in [false, true] {
            let radio = FakeRadio::new();
            radio.set_os_answers_unflagged_subscribe(answers);
            let dispatch = DispatchRadio::Synthetic(Box::new(radio));
            assert_eq!(dispatch.os_answers_unflagged_subscribe(), answers);
        }
    }

    #[tokio::test]
    async fn staged_gatt_accesses_report_exact_instances_grouped_by_kind() {
        let radio = FakeRadio::new();
        let level = "00002a19-0000-1000-8000-00805f9b34fb";
        let battery = "0000180f-0000-1000-8000-00805f9b34fb";
        let user_description = "00002901-0000-1000-8000-00805f9b34fb";
        radio
            .write_characteristic("peer-1", battery, 1, level, 0, vec![1], true)
            .await
            .expect("write");
        radio
            .write_characteristic("peer-1", battery, 0, level, 1, vec![2], false)
            .await
            .expect("write without response");
        radio
            .read_descriptor("peer-1", battery, 0, level, 0, user_description, 1)
            .await
            .expect("descriptor read");
        radio
            .write_descriptor("peer-1", battery, 0, level, 0, user_description, 0, vec![3])
            .await
            .expect("descriptor write");
        let accesses = staged_gatt_accesses(&radio).expect("accesses");
        let summary: Vec<(String, u32, u32, Option<u32>)> = accesses
            .iter()
            .map(|access| {
                (
                    access.kind.clone(),
                    access.service_occurrence,
                    access.characteristic_occurrence,
                    access.descriptor_occurrence,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("write-with-response".to_owned(), 1, 0, None),
                ("write-without-response".to_owned(), 0, 1, None),
                ("descriptor-read".to_owned(), 0, 0, Some(1)),
                ("descriptor-write".to_owned(), 0, 0, Some(0)),
            ]
        );
        assert!(accesses
            .iter()
            .all(|access| access.peer_id == "peer-1" && access.service_uuid == battery));
        assert_eq!(
            accesses[2].descriptor_uuid.as_deref(),
            Some(user_description)
        );
    }

    #[test]
    fn staged_occurrences_beyond_u32_fail_loudly() {
        let error = staged_occurrence(u64::from(u32::MAX) + 1).expect_err("out of range");
        assert!(error
            .wire_message()
            .starts_with("protocol.violation|core|dispatch.staged-gatt-accesses|"));
    }

    #[tokio::test]
    async fn deferred_connect_dispatch_uses_shared_native_lease_authority() {
        let central = UbmCentral::open_synthetic("deferred-dispatch".into(), None)
            .await
            .unwrap();
        let connection = central
            .connect_when_available(ConnectOptions {
                peer_id: "peer".into(),
                lease: "lease".into(),
                timeout_ms: Some(1000),
                ticket: None,
            })
            .await
            .unwrap();
        assert!(connection.connection_generation.is_some());
        assert!(central
            .central
            .boundary()
            .synthetic("test")
            .unwrap()
            .calls()
            .iter()
            .any(|call| call == "connect_when_available"));
        assert_eq!(central.close().await.unwrap().state, "released");
    }

    #[tokio::test]
    async fn bonded_directory_dispatch_preserves_no_link_native_facts() {
        let central = UbmCentral::open_synthetic("bonded-directory-test".to_owned(), None)
            .await
            .unwrap();
        central
            .central
            .boundary()
            .synthetic("test")
            .unwrap()
            .set_bonded_directory_peers(vec![ubm_desktop::DirectoryPeer {
                peer_id: "AA:BB:CC:DD:EE:FF".into(),
                name: Some("saved peer".into()),
                connection: "disconnected",
            }]);
        let peers = central
            .bonded_peers(ControlOptions {
                timeout_ms: Some(1000),
                ticket: None,
            })
            .await
            .unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer_id, "AA:BB:CC:DD:EE:FF");
        assert_eq!(peers[0].connection, "disconnected");
        assert!(central.peer_records().await.unwrap().is_empty());
        assert_eq!(central.dispatch_counters().unwrap().connect, 0);
        assert_eq!(central.close().await.unwrap().state, "released");
    }

    #[tokio::test]
    async fn directory_dispatch_preserves_os_facts_without_native_lease() {
        let central = UbmCentral::open_synthetic("directory-test".to_owned(), None)
            .await
            .unwrap();
        central
            .stage_directory_peers(vec![StageDirectoryPeer {
                peer_id: "00e2ce71-3ba4-6569-e3de-3081ce0c95fb".to_owned(),
                name: Some("SIM".to_owned()),
            }])
            .unwrap();
        let peers = central
            .connected_peers(ConnectedPeersOptions {
                services: vec!["0000180d-0000-1000-8000-00805f9b34fb".to_owned()],
                timeout_ms: Some(1000),
                ticket: None,
            })
            .await
            .unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].connection, "connected");
        let peer = central
            .resolve_peer(PeerControlOptions {
                peer_id: peers[0].peer_id.clone(),
                timeout_ms: Some(1000),
                ticket: None,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(peer.name, Either::A(ref name) if name == "SIM"));
        let unnamed = DirectoryPeerInfo::from(ubm_desktop::DirectoryPeer {
            peer_id: "unnamed".to_owned(),
            name: None,
            connection: "unknown",
        });
        assert!(matches!(unnamed.name, Either::B(Null)));
        assert_eq!(peer.connection, "unknown");
        assert!(central.peer_records().await.unwrap().is_empty());
        assert_eq!(central.dispatch_counters().unwrap().connect, 0);
        assert_eq!(central.close().await.unwrap().state, "released");
    }

    #[tokio::test]
    async fn ordered_wire_version_refuses_before_radio_effect() {
        let central = UbmCentral::open_synthetic("ordered-version".into(), None)
            .await
            .unwrap();
        let id = central.reserve_ordered_group("peer".into()).unwrap();
        let before = central.staged_radio_calls().await.unwrap();
        let result = central
            .open_ordered_group(OrderedOpenOptions {
                wire_version: 4,
                metadata_version: Some(2),
                peer_id: "peer".into(),
                collection_id: id,
                lease: "lease".into(),
                connection_generation: "connection".into(),
                database_generation: "database".into(),
                members: vec![],
                max_items: 1,
                max_bytes: 1,
                max_controls: 1,
                timeout_ms: Some(100),
                ticket: None,
            })
            .await;
        assert!(result.is_err());
        assert_eq!(central.staged_radio_calls().await.unwrap(), before);
        central.close().await.unwrap();
    }

    #[tokio::test]
    async fn ordered_public_native_flow_preserves_interleaving_loss_and_close() {
        let central = std::sync::Arc::new(
            UbmCentral::open_synthetic("ordered-flow".to_owned(), None)
                .await
                .unwrap(),
        );
        central
            .stage_advertisement(StageAdvertisementInput {
                address_type: None,
                peer_id: "peer-1".into(),
                address: None,
                rssi: Some(-50),
                local_name: None,
                service_uuids: Some(vec![HRM_SERVICE.into()]),
                manufacturer_data: None,
                service_data: None,
                tx_power: None,
                solicited_service_uuids: None,
                overflow_service_uuids: None,
                connectable: None,
                source: None,
            })
            .await
            .unwrap();
        central
            .connect(ConnectOptions {
                peer_id: "peer-1".into(),
                lease: "lease-a".into(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        let mut services = hrm_services();
        services[0].characteristics.push(StageCharacteristic {
            uuid: HRM_MEASUREMENT.into(),
            occurrence: 1,
            properties: StageProperties {
                read: true,
                write: false,
                write_without_response: false,
                notify: true,
                indicate: false,
            },
            descriptors: vec![],
        });
        central
            .stage_services("peer-1".into(), services)
            .await
            .unwrap();
        central
            .discover(LeaseOptions {
                peer_id: "peer-1".into(),
                lease: "lease-a".into(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        central
            .connect(ConnectOptions {
                peer_id: "peer-1".into(),
                lease: "lease-b".into(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        let peer = central
            .peer_records()
            .await
            .unwrap()
            .into_iter()
            .find(|peer| peer.peer_id == "peer-1")
            .unwrap();
        central
            .subscribe(SubscribeOptions {
                peer_id: "peer-1".into(),
                lease: "lease-a".into(),
                selector: selector_input(),
                consumer: "lease-a-consumer".into(),
                delivery_mode: None,
                preferred_delivery_mode: None,
                overflow_policy: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        let id = central.reserve_ordered_group("peer-1".into()).unwrap();
        let members = (0..2)
            .map(|occurrence| {
                let mut selector = selector_input();
                selector.characteristic_occurrence = Some(occurrence);
                OrderedMemberInput {
                    member_id: occurrence.to_string(),
                    selector,
                    delivery_mode: None,
                    preferred_delivery_mode: None,
                }
            })
            .collect();
        central
            .open_ordered_group(OrderedOpenOptions {
                wire_version: 5,
                metadata_version: Some(2),
                peer_id: "peer-1".into(),
                collection_id: id.clone(),
                lease: "lease-b".into(),
                connection_generation: peer.connection_generation.unwrap(),
                database_generation: peer.database_generation.unwrap(),
                members,
                max_items: 16,
                max_bytes: 1024,
                max_controls: 4,
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        let fake = central
            .central
            .boundary()
            .synthetic("ordered-race")
            .unwrap();
        let fences_before = fake
            .calls()
            .iter()
            .filter(|call| *call == "notification_fence")
            .count();
        fake.block_op(FaultOp::NotificationFence);
        let releasing = {
            let central = central.clone();
            tokio::spawn(async move {
                central
                    .disconnect(LeaseOptions {
                        peer_id: "peer-1".into(),
                        lease: "lease-a".into(),
                        timeout_ms: Some(5000),
                        ticket: None,
                    })
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fake
                .calls()
                .iter()
                .filter(|call| *call == "notification_fence")
                .count()
                == fences_before
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let joining = {
            let central = central.clone();
            tokio::spawn(async move {
                central
                    .connect(ConnectOptions {
                        peer_id: "peer-1".into(),
                        lease: "lease-c".into(),
                        timeout_ms: Some(5000),
                        ticket: None,
                    })
                    .await
            })
        };
        // A different lease may join while this lease releases; the existing
        // ordered owner keeps its connection alive independently.
        fake.unblock_op(FaultOp::NotificationFence);
        releasing.await.unwrap().unwrap();
        joining.await.unwrap().unwrap();
        for (occurrence, byte) in [(0, 1), (1, 2), (0, 3)] {
            central
                .stage_notification(StageNotificationInput {
                    peer_id: "peer-1".into(),
                    service_uuid: HRM_SERVICE.into(),
                    service_occurrence: Some(0),
                    characteristic_uuid: HRM_MEASUREMENT.into(),
                    characteristic_occurrence: Some(occurrence),
                    epoch: None,
                    value: Buffer::from(vec![byte]),
                    source_failure: None,
                })
                .await
                .unwrap();
        }
        central
            .stage_ordered_source_loss("peer-1".into(), Some("7".into()))
            .unwrap();
        let options = || OrderedGroupOptions {
            peer_id: "peer-1".into(),
            collection_id: id.clone(),
            timeout_ms: Some(5000),
            ticket: None,
        };
        let mut records = Vec::new();
        for _ in 0..20 {
            let envelope = central.poll_ordered_group(options()).await.unwrap();
            if let Some(delivery_id) = envelope.delivery_id {
                central
                    .acknowledge_ordered_delivery(OrderedDeliveryOptions {
                        peer_id: "peer-1".into(),
                        collection_id: id.clone(),
                        delivery_id,
                    })
                    .await
                    .unwrap();
                records.push(serde_json::from_str::<serde_json::Value>(&envelope.record).unwrap());
            }
            if records.len() == 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            records
                .iter()
                .map(|record| record["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["value", "value", "value", "loss"]
        );
        assert_eq!(
            records
                .iter()
                .take(3)
                .map(|record| record["memberId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["0", "1", "0"]
        );
        assert_eq!(records[3]["loss"]["count"], "7");
        assert_eq!(
            central.close_ordered_group(options()).await.unwrap(),
            "pending-drain"
        );
        let terminal = central.poll_ordered_group(options()).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&terminal.record).unwrap()["kind"],
            "terminal"
        );
        central
            .acknowledge_ordered_delivery(OrderedDeliveryOptions {
                peer_id: "peer-1".into(),
                collection_id: id.clone(),
                delivery_id: terminal.delivery_id.unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(
            central.close_ordered_group(options()).await.unwrap(),
            "released"
        );
        central.acknowledge_ordered_group(options()).await.unwrap();
        central.forget_ordered_group(options()).await.unwrap();
        central.close().await.unwrap();
    }

    #[tokio::test]
    async fn synthetic_flow_runs_ops_in_rust() {
        let central = UbmCentral::open_synthetic("dispatch-test-a".to_owned(), None)
            .await
            .expect("open");
        let session = central
            .start_scan(ScanOptions {
                owner: "dispatch-test-a".to_owned(),
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                service_uuids: None,
                timeout_ms: Some(5000),
                ticket: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
            })
            .await
            .expect("scan");
        assert!(!session.operation_id.is_empty());
        central
            .stage_advertisement(StageAdvertisementInput {
                address_type: None,
                peer_id: "peer-1".to_owned(),
                address: None,
                rssi: Some(-60),
                local_name: None,
                service_uuids: Some(vec![HRM_SERVICE.to_owned()]),
                manufacturer_data: None,
                service_data: None,
                tx_power: None,
                solicited_service_uuids: None,
                overflow_service_uuids: None,
                connectable: None,
                source: None,
            })
            .await
            .expect("stage");
        let mut observed = None;
        for _ in 0..200 {
            observed = central.take_advertisement().await.expect("take");
            if observed.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let observed = observed.expect("forwarded observation");
        assert_eq!(observed.peer_id, "peer-1");
        assert_eq!(observed.rssi, Some(-60));
        central
            .stop_scan(session.operation_id.clone(), None)
            .await
            .expect("stop");
        let handle = central
            .connect(ConnectOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("connect");
        assert!(!handle.peer_key.is_empty());
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .expect("stage services");
        let report = central
            .discover(LeaseOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
            .expect("discover");
        assert_eq!(report.paths_registered, 3);
        let paths = central
            .discovered_paths("peer-1".to_owned())
            .await
            .expect("paths");
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[1].properties, 0x09);
        let value = central
            .read(ReadOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("read");
        assert_eq!(value.value.as_ref(), &[0x42u8][..]);
        assert_eq!(value.provenance, "read-response");
        central
            .stage_read_provenance("read-or-notification".to_owned())
            .await
            .expect("stage provenance");
        let fused = central
            .read(ReadOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("read while notifying");
        assert_eq!(fused.provenance, "read-or-notification");
        assert!(
            central
                .stage_read_provenance("notification".to_owned())
                .await
                .is_err(),
            "an unknown provenance word is refused"
        );
        central
            .stage_read_provenance("read-response".to_owned())
            .await
            .expect("restore provenance");
        central
            .subscribe(SubscribeOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                consumer: "app".to_owned(),
                delivery_mode: None,
                preferred_delivery_mode: None,
                overflow_policy: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("subscribe");
        central
            .stage_notification(StageNotificationInput {
                peer_id: "peer-1".to_owned(),
                service_uuid: HRM_SERVICE.to_owned(),
                service_occurrence: Some(0),
                characteristic_uuid: HRM_MEASUREMENT.to_owned(),
                characteristic_occurrence: Some(0),
                epoch: None,
                value: Buffer::from(vec![0x06, 0x40]),
                source_failure: None,
            })
            .await
            .expect("stage notification");
        let mut note = None;
        for _ in 0..200 {
            note = central
                .take_notification(SubscriptionOptions {
                    peer_id: "peer-1".to_owned(),
                    selector: selector_input(),
                    consumer: "app".to_owned(),
                    timeout_ms: None,
                    ticket: None,
                })
                .await
                .expect("take");
            if note.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(note.expect("note").as_ref(), &[0x06u8, 0x40][..]);
        let disabled = central
            .unsubscribe(SubscriptionOptions {
                peer_id: "peer-1".to_owned(),
                selector: selector_input(),
                consumer: "app".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
            .expect("unsubscribe");
        assert!(disabled);
        central
            .disconnect(LeaseOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
            .expect("disconnect");
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn terminal_scope_refuses_scan_activation_without_its_preactivated_reservation() {
        let central = UbmCentral::open_synthetic("dispatch-terminal-scope".to_owned(), None)
            .await
            .expect("open");
        let failure = central
            .start_scan(ScanOptions {
                owner: "dispatch-terminal-scope".to_owned(),
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                service_uuids: None,
                terminal_evidence_scope: Some(TerminalEvidenceScopeInput {
                    manager_id: "manager".to_owned(),
                    operation_id: "operation".to_owned(),
                    incarnation: "incarnation".to_owned(),
                }),
                timeout_ms: Some(5000),
                ticket: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
            })
            .await
            .expect_err("a scope without the trusted reservation must not activate a radio source");
        assert!(
            failure
                .reason
                .starts_with("capability.unsupported|stream|dispatch.scan-start"),
            "{}",
            failure.reason
        );
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn synthetic_timeout_and_dispose_refuse_loudly() {
        let central = UbmCentral::open_synthetic("dispatch-test-b".to_owned(), None)
            .await
            .expect("open");
        central
            .stage_advertisement(StageAdvertisementInput {
                address_type: None,
                peer_id: "peer-9".to_owned(),
                address: None,
                rssi: Some(-70),
                local_name: None,
                service_uuids: None,
                manufacturer_data: None,
                service_data: None,
                tx_power: None,
                solicited_service_uuids: None,
                overflow_service_uuids: None,
                connectable: None,
                source: None,
            })
            .await
            .expect("stage");
        central
            .block_radio_op("connect".to_owned())
            .await
            .expect("block");
        let error = match central
            .connect(ConnectOptions {
                peer_id: "peer-9".to_owned(),
                lease: "lease-a".to_owned(),
                timeout_ms: Some(200),
                ticket: None,
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("blocked connect must time out"),
        };
        // Finding 161: a connect whose deadline expires before any link came
        // up is `connection.failed` (caller-decides) on every host.
        assert!(
            error
                .reason
                .starts_with("connection.failed|connection|connection.connect|caller-decides|"),
            "{}",
            error.reason
        );
        assert!(
            error.reason.contains("\"code\":\"deadline-expired\""),
            "{}",
            error.reason
        );
        central
            .unblock_radio_op("connect".to_owned())
            .await
            .expect("unblock");
        central.close().await.expect("close");
        central.close().await.expect("close idempotent");
        let error = match central
            .start_scan(ScanOptions {
                owner: "dispatch-test-b".to_owned(),
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                service_uuids: None,
                timeout_ms: Some(100),
                ticket: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("post-close scan must refuse"),
        };
        assert!(
            error.reason.starts_with("adapter.unavailable|"),
            "{}",
            error.reason
        );
    }

    #[tokio::test]
    async fn synthetic_stop_scan_targets_only_its_own_scan() {
        let central = UbmCentral::open_synthetic("dispatch-test-c".to_owned(), None)
            .await
            .expect("open");
        let first = central
            .start_scan(ScanOptions {
                owner: "dispatch-test-c".to_owned(),
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                service_uuids: None,
                timeout_ms: Some(5000),
                ticket: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
            })
            .await
            .expect("scan");
        assert_eq!(
            central
                .stop_scan(first.operation_id.clone(), None)
                .await
                .expect("stop"),
            "stopped"
        );
        let second = central
            .start_scan(ScanOptions {
                owner: "dispatch-test-c".to_owned(),
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                service_uuids: None,
                timeout_ms: Some(5000),
                ticket: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
            })
            .await
            .expect("restart");
        assert_eq!(
            central
                .stop_scan(first.operation_id.clone(), None)
                .await
                .expect("stale stop"),
            "not-active",
            "a stale scan id never stops the newer scan"
        );
        assert_eq!(
            central
                .stop_scan(second.operation_id.clone(), None)
                .await
                .expect("own stop"),
            "stopped"
        );
        central.close().await.expect("close");
    }

    async fn connected_synthetic(owner: &str) -> UbmCentral {
        connected_synthetic_with_options(owner, None).await
    }

    async fn connected_synthetic_with_options(
        owner: &str,
        options: Option<SyntheticOptions>,
    ) -> UbmCentral {
        let central = UbmCentral::open_synthetic(owner.to_owned(), options)
            .await
            .expect("open");
        central
            .stage_advertisement(StageAdvertisementInput {
                address_type: None,
                peer_id: "peer-1".to_owned(),
                address: None,
                rssi: Some(-60),
                local_name: None,
                service_uuids: None,
                manufacturer_data: None,
                service_data: None,
                tx_power: None,
                solicited_service_uuids: None,
                overflow_service_uuids: None,
                connectable: None,
                source: None,
            })
            .await
            .expect("stage");
        let mut connected = None;
        for _ in 0..200 {
            match central
                .connect(ConnectOptions {
                    peer_id: "peer-1".to_owned(),
                    lease: "lease-a".to_owned(),
                    timeout_ms: Some(5000),
                    ticket: None,
                })
                .await
            {
                Ok(handle) => {
                    connected = Some(handle);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
        connected.expect("connect after the observation is ingested");
        central
    }

    fn lease(timeout_ms: Option<u32>) -> LeaseOptions {
        LeaseOptions {
            peer_id: "peer-1".to_owned(),
            lease: "lease-a".to_owned(),
            timeout_ms,
            ticket: None,
        }
    }

    #[tokio::test]
    async fn gatt_admission_and_disconnect_keep_the_actual_callers_lease() {
        let central = connected_synthetic("dispatch-caller-lease").await;
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .unwrap();
        central.discover(lease(None)).await.unwrap();
        let request = |owner: &str| ReadOptions {
            peer_id: "peer-1".to_owned(),
            lease: owner.to_owned(),
            selector: selector_input(),
            timeout_ms: Some(5000),
            ticket: None,
        };
        let before = central.staged_radio_calls().await.unwrap();
        let descriptor = || {
            let mut selector = selector_input();
            selector.descriptor_uuid = Some("00002901-0000-1000-8000-00805f9b34fb".to_owned());
            selector.descriptor_occurrence = Some(0);
            selector
        };
        let rejected = [
            central.read(request("not-owned")).await.map(|_| ()),
            central
                .write(WriteOptions {
                    peer_id: "peer-1".to_owned(),
                    lease: "not-owned".to_owned(),
                    selector: selector_input(),
                    value: Buffer::from(vec![1]),
                    mode: Some("with-response".to_owned()),
                    timeout_ms: Some(5000),
                    ticket: None,
                })
                .await,
            central
                .read_descriptor(ReadOptions {
                    selector: descriptor(),
                    ..request("not-owned")
                })
                .await
                .map(|_| ()),
            central
                .write_descriptor(WriteDescriptorOptions {
                    peer_id: "peer-1".to_owned(),
                    lease: "not-owned".to_owned(),
                    selector: descriptor(),
                    value: Buffer::from(vec![1]),
                    timeout_ms: Some(5000),
                    ticket: None,
                })
                .await,
            central
                .subscribe(SubscribeOptions {
                    peer_id: "peer-1".to_owned(),
                    lease: "not-owned".to_owned(),
                    selector: selector_input(),
                    consumer: "unowned-consumer".to_owned(),
                    delivery_mode: None,
                    preferred_delivery_mode: None,
                    overflow_policy: None,
                    terminal_evidence_scope: None,
                    terminal_evidence_scope_utf16le: None,
                    terminal_evidence_operation: None,
                    timeout_ms: Some(5000),
                    ticket: None,
                })
                .await
                .map(|_| ()),
        ];
        for outcome in rejected {
            let refusal = outcome.expect_err("unowned caller refused");
            assert!(
                refusal.reason.starts_with("ownership.denied|"),
                "{}",
                refusal.reason
            );
        }
        assert_eq!(central.staged_radio_calls().await.unwrap(), before);
        central
            .connect(ConnectOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-b".to_owned(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        central
            .discover(LeaseOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-b".to_owned(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        assert_eq!(
            central.disconnect(lease(None)).await.unwrap().state,
            "released"
        );
        assert!(!central
            .read(request("lease-b"))
            .await
            .unwrap()
            .value
            .is_empty());
        let refusal = central
            .read(request("lease-a"))
            .await
            .err()
            .expect("released caller refused");
        assert!(
            refusal.reason.starts_with("ownership.denied|"),
            "{}",
            refusal.reason
        );
        central.close().await.unwrap();
    }

    #[tokio::test]
    async fn caller_release_removes_only_its_notification_consumer() {
        let central = connected_synthetic("dispatch-scoped-consumers").await;
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .unwrap();
        central.discover(lease(None)).await.unwrap();
        central
            .connect(ConnectOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-b".to_owned(),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        central
            .discover(LeaseOptions {
                lease: "lease-b".to_owned(),
                ..lease(None)
            })
            .await
            .unwrap();
        for (owner, consumer) in [("lease-a", "consumer-a"), ("lease-b", "consumer-b")] {
            central
                .subscribe(SubscribeOptions {
                    peer_id: "peer-1".to_owned(),
                    lease: owner.to_owned(),
                    selector: selector_input(),
                    consumer: consumer.to_owned(),
                    delivery_mode: None,
                    preferred_delivery_mode: None,
                    overflow_policy: None,
                    terminal_evidence_scope: None,
                    terminal_evidence_scope_utf16le: None,
                    terminal_evidence_operation: None,
                    timeout_ms: Some(5000),
                    ticket: None,
                })
                .await
                .unwrap();
        }
        let subscription = |consumer: &str| SubscriptionOptions {
            peer_id: "peer-1".to_owned(),
            selector: selector_input(),
            consumer: consumer.to_owned(),
            timeout_ms: Some(5000),
            ticket: None,
        };
        assert_eq!(
            central.disconnect(lease(None)).await.unwrap().state,
            "released"
        );
        assert_eq!(
            central
                .poll_notification(subscription("consumer-a"))
                .await
                .unwrap()
                .kind,
            "closed"
        );
        assert_eq!(
            central
                .poll_notification(subscription("consumer-b"))
                .await
                .unwrap()
                .kind,
            "empty"
        );
        central
            .stage_notification(StageNotificationInput {
                peer_id: "peer-1".to_owned(),
                service_uuid: HRM_SERVICE.to_owned(),
                service_occurrence: Some(0),
                characteristic_uuid: HRM_MEASUREMENT.to_owned(),
                characteristic_occurrence: Some(0),
                epoch: None,
                value: Buffer::from(vec![0, 72]),
                source_failure: None,
            })
            .await
            .unwrap();
        let value = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let poll = central
                    .poll_notification(subscription("consumer-b"))
                    .await
                    .unwrap();
                if poll.kind != "empty" {
                    break poll;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("surviving consumer receives the staged value");
        assert_eq!(value.kind, "value");
        assert_eq!(value.value.unwrap().as_ref(), &[0, 72]);
        assert_eq!(
            central
                .poll_notification(subscription("consumer-a"))
                .await
                .unwrap()
                .kind,
            "closed"
        );
        assert!(central
            .unsubscribe(subscription("consumer-b"))
            .await
            .unwrap());
        assert_eq!(central.close().await.unwrap().state, "released");
    }

    #[tokio::test]
    async fn notification_source_failure_reaches_napi_as_structured_error() {
        let central = connected_synthetic("notification-source-failure").await;
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .unwrap();
        central.discover(lease(None)).await.unwrap();
        central
            .subscribe(SubscribeOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                consumer: "consumer".to_owned(),
                delivery_mode: None,
                preferred_delivery_mode: None,
                overflow_policy: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .unwrap();
        let stage = |source_failure| StageNotificationInput {
            peer_id: "peer-1".to_owned(),
            service_uuid: HRM_SERVICE.to_owned(),
            service_occurrence: Some(0),
            characteristic_uuid: HRM_MEASUREMENT.to_owned(),
            characteristic_occurrence: Some(0),
            epoch: None,
            value: Buffer::from(vec![7]),
            source_failure,
        };
        central.stage_notification(stage(None)).await.unwrap();
        central
            .stage_notification(stage(Some(StagePlatformDetail {
                domain: "test-radio".to_owned(),
                code: "radio-failed".to_owned(),
                message: Some("source stopped".to_owned()),
                metadata: None,
            })))
            .await
            .unwrap();
        let options = || SubscriptionOptions {
            peer_id: "peer-1".to_owned(),
            selector: selector_input(),
            consumer: "consumer".to_owned(),
            timeout_ms: Some(5000),
            ticket: None,
        };
        let (value, failure) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut value = None;
            loop {
                match central.poll_notification(options()).await {
                    Ok(poll) if poll.kind == "value" => value = poll.value,
                    Ok(poll) if poll.kind == "empty" => tokio::task::yield_now().await,
                    Ok(poll) => panic!("unexpected notification outcome {}", poll.kind),
                    Err(error) => break (value, error),
                }
            }
        })
        .await
        .expect("source failure is observable");
        assert_eq!(value.unwrap().as_ref(), &[7]);
        assert!(
            failure
                .reason
                .starts_with("platform.failure|gatt|gatt.notification|"),
            "{}",
            failure.reason
        );
        assert!(
            failure.reason.contains("radio-failed"),
            "{}",
            failure.reason
        );
        central.unsubscribe(options()).await.unwrap();
        assert_eq!(central.close().await.unwrap().state, "released");
    }

    #[tokio::test]
    async fn v2_source_failure_retains_a_bound_terminal_before_it_is_exposed() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-subscription-source-failure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test evidence directory");
        let central = connected_synthetic_with_options(
            "notification-source-failure-v2",
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".to_owned()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("4096".to_owned()),
            }),
        )
        .await;
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .expect("stage services");
        central.discover(lease(None)).await.expect("discover");
        let scope = TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "physical-subscription".to_owned(),
            incarnation: "1".to_owned(),
        };
        let reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "subscription".to_owned(),
                maximum_bytes: "4096".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: TerminalEvidenceScopeInput {
                    manager_id: scope.manager_id.clone(),
                    operation_id: scope.operation_id.clone(),
                    incarnation: scope.incarnation.clone(),
                },
            })
            .await
            .expect("reserve");
        central
            .bind_terminal_evidence_recipient(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind recipient before subscription");
        central
            .subscribe(SubscribeOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                consumer: "consumer".to_owned(),
                delivery_mode: None,
                preferred_delivery_mode: None,
                overflow_policy: None,
                terminal_evidence_scope: Some(scope),
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: Some("bluez.gatt.notification".to_owned()),
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("subscribe");
        central
            .stage_notification(StageNotificationInput {
                peer_id: "peer-1".to_owned(),
                service_uuid: HRM_SERVICE.to_owned(),
                service_occurrence: Some(0),
                characteristic_uuid: HRM_MEASUREMENT.to_owned(),
                characteristic_occurrence: Some(0),
                epoch: None,
                value: Buffer::from(vec![7]),
                source_failure: Some(StagePlatformDetail {
                    domain: "test-radio".to_owned(),
                    code: "radio-failed".to_owned(),
                    message: Some("source stopped".to_owned()),
                    metadata: None,
                }),
            })
            .await
            .expect("stage source failure");
        let options = || SubscriptionOptions {
            peer_id: "peer-1".to_owned(),
            selector: selector_input(),
            consumer: "consumer".to_owned(),
            timeout_ms: Some(5000),
            ticket: None,
        };
        let source_failure = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let poll = central
                    .poll_notification_v2(options())
                    .await
                    .expect("V2 poll");
                if poll.kind == "source-failed" {
                    break poll;
                }
                assert_eq!(poll.kind, "empty", "only the staged failure is expected");
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("source failure becomes a V2 pending terminal");
        assert!(source_failure
            .source_failure
            .expect("raw source failure")
            .starts_with("platform.failure|gatt|gatt.notification|"));
        let pending = source_failure
            .terminal_evidence
            .expect("bound V2 source failure retains terminal evidence");
        assert_eq!(pending.reservation_id, reservation.reservation_id);
        let bytes = central
            .terminal_evidence()
            .as_ref()
            .expect("ledger")
            .staged("subscription", "trusted-recipient")
            .expect("stage before V2 exposes token")
            .into_iter()
            .find(|record| record.reservation_id == pending.reservation_id)
            .expect("the exact reservation was staged")
            .canonical_bytes;
        let committed = central
            .commit_terminal_evidence(TerminalEvidenceCommitOptions {
                reservation_id: pending.reservation_id,
                canonical_bytes: Buffer::from(bytes.clone()),
                digest: terminal_digest_hex(Sha256::digest(&bytes).into()),
            })
            .await
            .expect("commit the exact staged terminal");
        assert!(
            committed.reference.is_some(),
            "commit durable source failure"
        );
        central
            .acknowledge_terminal_evidence(TerminalEvidenceAcknowledgeOptions {
                pending_token: pending.pending_token,
            })
            .expect("acknowledge retained source failure");
        central.close().await.expect("close");
        drop(central);
        std::fs::remove_dir_all(directory).expect("remove evidence directory");
    }

    #[test]
    fn subscription_source_failure_evidence_matches_provider_normalization_without_native_platform()
    {
        let binding = TerminalEvidenceBinding {
            scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: "subscription".to_owned(),
                manager_id: "manager".to_owned(),
                operation_id: "physical-subscription".to_owned(),
                incarnation: "1".to_owned(),
                scope_utf16le: None,
            },
            reservation_id: "reservation".to_owned(),
            recipient: Some("trusted-recipient".to_owned()),
            terminal_operation: Some("direct-gatt.gatt.notification".to_owned()),
        };
        let error = DesktopError::subscribe_failed("peer source control queue overflow");
        let bytes = canonical_subscription_source_failure_bytes(
            &binding,
            &error,
            binding.terminal_operation.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"formatVersion\":1,\"scope\":{\"incarnation\":\"1\",\"managerId\":\"manager\",\"operationId\":\"physical-subscription\"},\"terminal\":{\"droppedBytes\":0,\"droppedItems\":0,\"error\":{\"code\":\"gatt.subscribe-failed\",\"domain\":\"gatt\",\"operation\":\"direct-gatt.gatt.notification\",\"platform\":{\"code\":\"core-detail\",\"domain\":\"desktop-rust-core\",\"metadata\":{\"coreOperation\":\"gatt.subscribe\"},\"safeMessage\":\"peer source control queue overflow\"},\"retryability\":\"never\"},\"kind\":\"terminal\",\"reason\":\"source-failed\",\"replacedItems\":0}}"
        );
    }

    #[test]
    fn subscription_source_failure_evidence_marks_literal_singleton_bytes_metadata() {
        let binding = TerminalEvidenceBinding {
            scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: "subscription".to_owned(),
                manager_id: "manager".to_owned(),
                operation_id: "physical-subscription".to_owned(),
                incarnation: "1".to_owned(),
                scope_utf16le: None,
            },
            reservation_id: "reservation".to_owned(),
            recipient: Some("trusted-recipient".to_owned()),
            terminal_operation: Some("bluez.gatt.notification".to_owned()),
        };
        let error = DesktopError::subscribe_failed("source stopped").with_platform(
            PlatformDetail::new("test-radio", "radio-failed")
                .with_message("source stopped")
                .with_metadata("$bytes", PlatformValue::Text("00ff".to_owned())),
        );
        let bytes = canonical_subscription_source_failure_bytes(
            &binding,
            &error,
            binding.terminal_operation.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"encodingVersion\":2,\"formatVersion\":1,\"scope\":{\"incarnation\":\"1\",\"managerId\":\"manager\",\"operationId\":\"physical-subscription\"},\"terminal\":{\"droppedBytes\":0,\"droppedItems\":0,\"error\":{\"code\":\"gatt.subscribe-failed\",\"domain\":\"gatt\",\"operation\":\"bluez.gatt.notification\",\"platform\":{\"code\":\"radio-failed\",\"domain\":\"test-radio\",\"metadata\":{\"$bytes\":[\"00ff\"]},\"safeMessage\":\"source stopped\"},\"retryability\":\"never\"},\"kind\":\"terminal\",\"reason\":\"source-failed\",\"replacedItems\":0}}"
        );
    }

    #[test]
    fn subscription_source_failure_evidence_preserves_singleton_bytes_metadata_scalars() {
        let binding = TerminalEvidenceBinding {
            scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: "subscription".to_owned(),
                manager_id: "manager".to_owned(),
                operation_id: "physical-subscription".to_owned(),
                incarnation: "1".to_owned(),
                scope_utf16le: None,
            },
            reservation_id: "reservation".to_owned(),
            recipient: Some("trusted-recipient".to_owned()),
            terminal_operation: Some("bluez.gatt.notification".to_owned()),
        };
        for (value, expected) in [
            (
                PlatformValue::Text("00ff".to_owned()),
                serde_json::json!(["00ff"]),
            ),
            (PlatformValue::Int(42), serde_json::json!([42])),
            (PlatformValue::Bool(true), serde_json::json!([true])),
        ] {
            let error = DesktopError::subscribe_failed("source stopped").with_platform(
                PlatformDetail::new("test-radio", "radio-failed").with_metadata("$bytes", value),
            );
            let bytes = canonical_subscription_source_failure_bytes(
                &binding,
                &error,
                binding.terminal_operation.as_deref().unwrap(),
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["encodingVersion"], 2);
            assert_eq!(
                value["terminal"]["error"]["platform"]["metadata"]["$bytes"],
                expected
            );
        }
    }

    #[test]
    fn subscription_source_failure_evidence_leaves_ordinary_platform_metadata_unmarked() {
        let binding = TerminalEvidenceBinding {
            scope: ubm_desktop::terminal_evidence_ledger::TerminalEvidenceScope {
                producer: "subscription".to_owned(),
                manager_id: "manager".to_owned(),
                operation_id: "physical-subscription".to_owned(),
                incarnation: "1".to_owned(),
                scope_utf16le: None,
            },
            reservation_id: "reservation".to_owned(),
            recipient: Some("trusted-recipient".to_owned()),
            terminal_operation: Some("bluez.gatt.notification".to_owned()),
        };
        let error = DesktopError::subscribe_failed("source stopped").with_platform(
            PlatformDetail::new("test-radio", "radio-failed")
                .with_message("source stopped")
                .with_metadata("status", PlatformValue::Int(42)),
        );
        let bytes = canonical_subscription_source_failure_bytes(
            &binding,
            &error,
            binding.terminal_operation.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"formatVersion\":1,\"scope\":{\"incarnation\":\"1\",\"managerId\":\"manager\",\"operationId\":\"physical-subscription\"},\"terminal\":{\"droppedBytes\":0,\"droppedItems\":0,\"error\":{\"code\":\"gatt.subscribe-failed\",\"domain\":\"gatt\",\"operation\":\"bluez.gatt.notification\",\"platform\":{\"code\":\"radio-failed\",\"domain\":\"test-radio\",\"metadata\":{\"status\":42},\"safeMessage\":\"source stopped\"},\"retryability\":\"never\"},\"kind\":\"terminal\",\"reason\":\"source-failed\",\"replacedItems\":0}}"
        );
    }

    #[test]
    fn platform_check_accepts_only_the_compiled_radio() {
        let compiled = compiled_platform().expect("desktop test host");
        check_platform(compiled).expect("compiled platform opens");
        for other in ["bluez", "corebluetooth", "winrt"] {
            if other == compiled {
                continue;
            }
            let error = check_platform(other).expect_err("foreign platform");
            assert!(
                error
                    .wire_message()
                    .starts_with("capability.unavailable|platform|dispatch.open.platform|"),
                "{}",
                error.wire_message()
            );
        }
        let error = check_platform("android").expect_err("unknown platform");
        assert!(error.wire_message().starts_with("argument.invalid|core|"));
    }

    #[test]
    fn delivery_mode_parses_requirements_and_rejects_loudly() {
        assert_eq!(delivery_mode(None).expect("none"), None);
        assert_eq!(
            delivery_mode(Some("indication")).expect("indication"),
            Some(DeliveryMode::Indication)
        );
        assert_eq!(
            delivery_mode(Some("notification")).expect("notification"),
            Some(DeliveryMode::Notification)
        );
        let error = delivery_mode(Some("prefer-indication")).expect_err("preference is TS-side");
        assert!(error.wire_message().starts_with("argument.invalid|core|"));
    }

    #[test]
    fn desktop_error_carries_outcome_facts_on_the_wire() {
        let error = DispatchError::from(
            DesktopError::new(
                BleErrorCode::OperationTimedOut,
                BleErrorDomain::Gatt,
                "gatt.write",
            )
            .with_outcome(Some(CommitState::Unknown), Retryability::Never)
            .with_detail("late"),
        );
        assert_eq!(
            error.wire_message(),
            "operation.timed-out|gatt|gatt.write|never|unknown||late"
        );
        let retry = DispatchError::from(
            DesktopError::new(
                BleErrorCode::OperationAborted,
                BleErrorDomain::Gatt,
                "gatt.read",
            )
            .with_outcome(
                Some(CommitState::NotDispatched),
                Retryability::CallerDecides,
            ),
        );
        assert_eq!(
            retry.wire_message(),
            "operation.aborted|gatt|gatt.read|caller-decides|not-dispatched||"
        );
    }

    #[test]
    fn build_identity_is_the_frozen_schema_with_the_core_revision() {
        let identity = crate::native_build_identity();
        assert!(identity.starts_with(
            "{\"schema\":\"ubm-native-build-identity/1\",\"binding\":\"napi\",\"contractRevision\":\""
        ));
        assert!(identity.contains(ubm_core::contracts::CONTRACT_REVISION));
        assert!(identity.contains("\"sourceDigest\":"));
        assert!(identity.contains("\"bindingSchema\":"));
    }

    #[tokio::test]
    async fn ticket_cancel_before_admission_aborts_without_a_radio_call() {
        let central = connected_synthetic("dispatch-test-ticket").await;
        let ticket = central.create_ticket(None).expect("ticket");
        let ack = central.cancel_ticket(ticket.clone()).await.expect("cancel");
        assert_eq!(ack.outcome, "recorded-before-admission");
        let error = match central
            .read(ReadOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                timeout_ms: Some(5000),
                ticket: Some(ticket.clone()),
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a pre-cancelled read must abort"),
        };
        assert!(
            error.reason.starts_with("operation.aborted|"),
            "{}",
            error.reason
        );
        assert!(central.release_ticket(ticket.clone()).expect("release"));
        assert!(!central.release_ticket(ticket).expect("release twice"));
        let unknown = match central.cancel_ticket("ticket-999".to_owned()).await {
            Err(error) => error,
            Ok(_) => panic!("unknown ticket"),
        };
        assert!(unknown.reason.starts_with("argument.invalid|"));
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn ticket_cancel_forwards_to_the_blocked_operation() {
        let central = std::sync::Arc::new(connected_synthetic("dispatch-test-forward").await);
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .expect("services");
        central.discover(lease(None)).await.expect("discover");
        central
            .block_radio_op("read".to_owned())
            .await
            .expect("block");
        let ticket = central.create_ticket(None).expect("ticket");
        let reader = {
            let central = std::sync::Arc::clone(&central);
            let ticket = ticket.clone();
            tokio::spawn(async move {
                central
                    .read(ReadOptions {
                        peer_id: "peer-1".to_owned(),
                        lease: "lease-a".to_owned(),
                        selector: selector_input(),
                        timeout_ms: Some(5000),
                        ticket: Some(ticket),
                    })
                    .await
                    .map(|_| ())
                    .map_err(|error| error.reason)
            })
        };
        let mut ack = None;
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let answer = central.cancel_ticket(ticket.clone()).await.expect("cancel");
            if answer.outcome == "forwarded" {
                ack = Some(answer);
                break;
            }
        }
        let ack = ack.expect("the admitted read is cancelled by its own op id");
        assert!(ack.operation_id.is_some());
        let outcome = reader.await.expect("join");
        let reason = outcome.expect_err("cancelled read");
        assert!(reason.starts_with("operation.aborted|"), "{reason}");
        central
            .unblock_radio_op("read".to_owned())
            .await
            .expect("unblock");
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn effective_mtu_crosses_the_boundary() {
        let central = connected_synthetic("dispatch-test-effective-mtu").await;
        central
            .stage_effective_mtu("peer-1".to_owned(), 515)
            .await
            .expect("stage mtu");
        assert_eq!(
            central
                .read_effective_mtu(lease(Some(2000)))
                .await
                .expect("effective mtu"),
            Some(515)
        );
        let counters = central.dispatch_counters().expect("counters");
        assert_eq!(counters.read_effective_mtu, 1);
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn rssi_adapter_state_and_events_cross_the_boundary() {
        let central = connected_synthetic("dispatch-test-events").await;
        central
            .stage_rssi("peer-1".to_owned(), -47)
            .await
            .expect("rssi");
        assert_eq!(
            central.read_rssi(lease(Some(2000))).await.expect("rssi"),
            -47
        );
        central
            .stage_adapter_state("powered-on".to_owned(), None)
            .await
            .expect("state");
        assert_eq!(
            central.adapter_state(None).await.expect("adapter"),
            "powered-on"
        );
        central
            .stage_adapter_state("powered-off".to_owned(), Some(true))
            .await
            .expect("announce");
        let mut adapter_event = None;
        for _ in 0..200 {
            adapter_event = central.take_adapter_event().await.expect("take");
            if adapter_event.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let adapter_event = adapter_event.expect("adapter event");
        assert_eq!(adapter_event.kind, "state");
        assert_eq!(adapter_event.state.as_deref(), Some("powered-off"));
        // The power-off is an adapter loss: the core releases the link
        // (`adapter-lost`) and then reports one reset (finding 57).
        let mut lifecycle = None;
        for _ in 0..200 {
            lifecycle = central.take_lifecycle_event().await.expect("take");
            if lifecycle.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let lifecycle = lifecycle.expect("lifecycle event");
        assert_eq!(lifecycle.kind, "adapter-lost");
        assert_eq!(lifecycle.peer_id.as_deref(), Some("peer-1"));
        assert!(lifecycle.connection_generation.is_some());
        let mut reset = None;
        for _ in 0..200 {
            reset = central.take_adapter_reset_event().await.expect("take");
            if reset.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let reset = reset.expect("adapter reset");
        assert_eq!(reset.kind, "reset");
        assert_eq!(reset.cause.as_deref(), Some("powered-off"));
        assert_eq!(reset.power.as_deref(), Some("powered-off"));
        assert!(reset.adapter_sequence.is_some());
        assert_eq!(
            reset.released_links.as_deref(),
            Some(&["peer-1".to_owned()][..])
        );
        let (previous, current) = (
            reset.previous.expect("previous"),
            reset.current.expect("current"),
        );
        assert_ne!(previous.backend_generation, current.backend_generation);
        let status = central.adapter_status().expect("status");
        assert_eq!(status.power.as_deref(), Some("powered-off"));
        assert!(status.lost);
        let counters = central.dispatch_counters().expect("counters");
        assert_eq!(counters.read_rssi, 1);
        assert_eq!(counters.adapter_state, 1);
        assert!(counters.connect >= 1);
        let report = central.close().await.expect("close");
        assert_eq!(report.state, "released", "{:?}", report.failures.len());
    }

    #[tokio::test]
    async fn subscribe_carries_the_requirement_and_reports_the_observation() {
        let central = connected_synthetic("dispatch-test-delivery").await;
        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .expect("services");
        central.discover(lease(None)).await.expect("discover");
        central
            .stage_observed_delivery("notification".to_owned())
            .await
            .expect("observed");
        let info = central
            .subscribe(SubscribeOptions {
                peer_id: "peer-1".to_owned(),
                lease: "lease-a".to_owned(),
                selector: selector_input(),
                consumer: "app".to_owned(),
                delivery_mode: Some("notification".to_owned()),
                preferred_delivery_mode: None,
                overflow_policy: None,
                terminal_evidence_scope: None,
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: None,
                timeout_ms: Some(5000),
                ticket: None,
            })
            .await
            .expect("subscribe");
        assert_eq!(info.delivery, "notification");
        assert_eq!(
            central.staged_delivery_requests().await.expect("requests"),
            vec![Some("notification".to_owned())]
        );
        let poll = central
            .poll_notification(SubscriptionOptions {
                peer_id: "peer-1".to_owned(),
                selector: selector_input(),
                consumer: "app".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
            .expect("poll");
        assert_eq!(poll.kind, "empty");
        central
            .stage_link_loss("peer-1".to_owned())
            .await
            .expect("loss");
        let mut invalidated = None;
        for _ in 0..200 {
            let poll = central
                .poll_notification(SubscriptionOptions {
                    peer_id: "peer-1".to_owned(),
                    selector: selector_input(),
                    consumer: "app".to_owned(),
                    timeout_ms: None,
                    ticket: None,
                })
                .await
                .expect("poll");
            if poll.kind != "empty" {
                invalidated = Some(poll);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let invalidated = invalidated.expect("link loss ends the stream");
        assert_eq!(invalidated.kind, "invalidated");
        assert_eq!(invalidated.cause.as_deref(), Some("link-ended"));
        central.close().await.expect("close");
    }

    #[tokio::test]
    async fn security_address_and_write_limits_cross_the_boundary() {
        let central = connected_synthetic("dispatch-test-parity").await;
        central
            .stage_security("peer-1".to_owned(), "not-bonded".to_owned(), Some(true))
            .await
            .expect("stage security");
        let peer = || PeerControlOptions {
            peer_id: "peer-1".to_owned(),
            timeout_ms: Some(2000),
            ticket: None,
        };
        let state = central.security_state(peer()).await.expect("state");
        assert_eq!(state.bond, "not-bonded");
        assert_eq!(state.pairing_possible, Some(true));
        central
            .stage_pair_outcome("peer-1".to_owned(), "paired".to_owned(), None)
            .await
            .expect("script pair");
        let paired = central
            .pair(PairOptions {
                peer_id: "peer-1".to_owned(),
                secure_connections: None,
                timeout_ms: Some(2000),
                ticket: None,
            })
            .await
            .expect("pair");
        assert_eq!(paired.outcome, "paired");
        let mut event = None;
        for _ in 0..200 {
            event = central.take_security_event().await.expect("take");
            if event.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let event = event.expect("security event after pair");
        assert_eq!(event.kind, "state");
        assert_eq!(event.state.expect("state").bond, "bonded");
        let directed = match central
            .pair(PairOptions {
                peer_id: "peer-1".to_owned(),
                secure_connections: Some("require".to_owned()),
                timeout_ms: Some(2000),
                ticket: None,
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a directed generation without a controller is unsupported"),
        };
        assert!(
            directed.reason.starts_with("capability.unsupported|"),
            "{}",
            directed.reason
        );
        assert_eq!(
            central
                .cancel_pairing(peer())
                .await
                .expect("cancel")
                .outcome,
            "not-pairing"
        );
        let unpaired = central.unpair(peer()).await.expect("unpair");
        assert!(
            unpaired == "unpaired" || unpaired == "already-unpaired",
            "{unpaired}"
        );

        central
            .stage_address(
                "AA:BB:CC:DD:EE:01".to_owned(),
                "public".to_owned(),
                "peer-7".to_owned(),
            )
            .await
            .expect("stage address");
        let resolved = central
            .resolve_address(ResolveAddressOptions {
                address: "aa:bb:cc:dd:ee:01".to_owned(),
                address_type: "public".to_owned(),
                timeout_ms: Some(2000),
                ticket: None,
            })
            .await
            .expect("resolve");
        assert_eq!(resolved, "peer-7");
        let kind = central
            .address_type(PeerControlOptions {
                peer_id: "peer-7".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
            .expect("address type");
        assert_eq!(kind.as_deref(), Some("public"));
        let bad = match central
            .resolve_address(ResolveAddressOptions {
                address: "not-an-address".to_owned(),
                address_type: "public".to_owned(),
                timeout_ms: None,
                ticket: None,
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("malformed address"),
        };
        assert!(
            bad.reason.starts_with("argument.invalid|"),
            "{}",
            bad.reason
        );

        central
            .stage_services("peer-1".to_owned(), hrm_services())
            .await
            .expect("services");
        central.discover(lease(None)).await.expect("discover");
        central
            .stage_write_limits("peer-1".to_owned(), 244, 182)
            .await
            .expect("limits");
        let limit = |with_response| MaximumWriteLengthOptions {
            peer_id: "peer-1".to_owned(),
            lease: "lease-a".to_owned(),
            selector: selector_input(),
            with_response,
            timeout_ms: None,
            ticket: None,
        };
        assert_eq!(
            central.maximum_write_length(limit(true)).await.expect("wr"),
            244
        );
        assert_eq!(
            central
                .maximum_write_length(limit(false))
                .await
                .expect("wwr"),
            182
        );
        central
            .stage_adapter_authorization("denied".to_owned(), None)
            .await
            .expect("auth");
        assert_eq!(
            central.adapter_authorization(None).await.expect("auth"),
            "denied"
        );
        central.close().await.expect("close");
    }

    #[test]
    fn capability_states_answer_per_desktop_os() {
        for platform in ["bluez", "corebluetooth", "winrt"] {
            let states = UbmCentral::capability_states(platform.to_owned(), None).expect("states");
            assert!(states
                .iter()
                .any(|row| row.id == "connection:direct" && row.state == "limited"));
            assert!(states
                .iter()
                .all(|row| row.state == "limited" || row.state == "unsupported"));
        }
        assert!(UbmCentral::capability_states("android".to_owned(), None).is_err());
    }

    #[test]
    fn staged_services_keep_occurrences() {
        let staged = staged_services(&hrm_services());
        assert_eq!(staged.len(), 1);
        let characteristic: &CharacteristicSnapshot = &staged[0].characteristics[0];
        assert_eq!(characteristic.occurrence, 0);
        assert!(characteristic.properties.read);
        assert!(characteristic.properties.notify);
        let descriptor: &DescriptorSnapshot = &characteristic.descriptors[0];
        assert_eq!(descriptor.occurrence, 0);
    }

    #[test]
    fn unstaged_terminal_evidence_preserves_retry_authority_in_dispatch_error() {
        let error = terminal_evidence_error(
            ubm_desktop::terminal_evidence_ledger::TerminalEvidenceError::NotStaged,
            "dispatch.terminal-evidence.handoff",
        );
        assert_eq!(error.code, BleErrorCode::LifecycleInvalidState.as_str());
        assert_eq!(error.domain, BleErrorDomain::Stream.as_str());
        assert_eq!(error.operation, "dispatch.terminal-evidence.handoff");
        assert!(error.detail.contains("retain source authority"));
    }

    #[tokio::test]
    async fn terminal_evidence_round_trip_is_scoped_and_release_is_idempotent() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-terminal-evidence-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test evidence directory");
        let central = UbmCentral::open_synthetic(
            "terminal-evidence".to_owned(),
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".to_owned()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("1024".to_owned()),
            }),
        )
        .await
        .expect("synthetic central");
        let reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "128".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: TerminalEvidenceScopeInput {
                    manager_id: "manager".to_owned(),
                    operation_id: "operation".to_owned(),
                    incarnation: "1".to_owned(),
                },
            })
            .await
            .expect("reserve");
        let bytes = b"exact terminal evidence".to_vec();
        central
            .stage_terminal_evidence(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
                Buffer::from(bytes.clone()),
            )
            .await
            .expect("stage trusted recovery bytes");
        let digest = terminal_digest_hex(sha2::Sha256::digest(&bytes).into());
        let committed = central
            .commit_terminal_evidence(TerminalEvidenceCommitOptions {
                reservation_id: reservation.reservation_id.clone(),
                canonical_bytes: Buffer::from(bytes.clone()),
                digest,
            })
            .await
            .expect("commit");
        assert_eq!(committed.kind, "committed");
        let read = central
            .read_terminal_evidence(
                committed.reference.clone().expect("reference"),
                "128".to_owned(),
            )
            .await
            .expect("read");
        assert_eq!(read.kind, "committed");
        assert_eq!(read.canonical_bytes.expect("bytes").to_vec(), bytes);
        central
            .release_terminal_evidence(reservation.reservation_id.clone())
            .await
            .expect("release");
        // Stream teardown abandons the reservation lease, not the committed
        // record. A renderer restart must still be able to recover the exact
        // bytes before its authenticated acknowledgement retires them.
        let retained = central
            .read_terminal_evidence(
                committed.reference.clone().expect("reference"),
                "128".to_owned(),
            )
            .await
            .expect("read retained evidence");
        assert_eq!(retained.kind, "committed");
        assert_eq!(
            retained.canonical_bytes.expect("retained bytes").to_vec(),
            bytes
        );
        let recovery_lease = "napi-test-recovery-lease".to_owned();
        let recovered = central
            .recover_terminal_evidence(TerminalEvidenceRecoverOptions {
                producer: "scan".to_owned(),
                recipient: "trusted-recipient".to_owned(),
                lease_id: recovery_lease.clone(),
            })
            .await
            .expect("recover under private lease");
        assert_eq!(recovered.len(), 1);
        assert!(central
            .acknowledge_recovered_terminal_evidence(TerminalEvidenceRecoveryAcknowledgeOptions {
                reference: committed.reference.clone().expect("ref"),
                reservation_id: reservation.reservation_id.clone(),
                lease_id: recovery_lease.clone(),
                producer: "scan".to_owned(),
                recipient: "other-recipient".to_owned(),
            })
            .await
            .is_err());
        let still_retained = central
            .read_terminal_evidence(
                committed.reference.clone().expect("reference"),
                "128".to_owned(),
            )
            .await
            .expect("read after rejected acknowledgement");
        assert_eq!(still_retained.kind, "committed");
        central
            .acknowledge_recovered_terminal_evidence(TerminalEvidenceRecoveryAcknowledgeOptions {
                reference: committed.reference.clone().expect("ref"),
                reservation_id: reservation.reservation_id.clone(),
                lease_id: recovery_lease.clone(),
                producer: "scan".to_owned(),
                recipient: "trusted-recipient".to_owned(),
            })
            .await
            .expect("acknowledge recovery");
        let retired = central
            .read_terminal_evidence(committed.reference.expect("reference"), "128".to_owned())
            .await
            .expect("read retirement result");
        assert_eq!(retired.kind, "missing");
        central.close().await.expect("close");
        drop(central);
        std::fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn evidence_bound_scan_terminal_is_retained_before_its_broadcast_copy() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-scan-terminal-retention-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test evidence directory");
        let central = UbmCentral::open_synthetic(
            "scan-terminal-retention".to_owned(),
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".to_owned()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("4096".to_owned()),
            }),
        )
        .await
        .expect("synthetic central");
        let scope = TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "scan-terminal".to_owned(),
            incarnation: "1".to_owned(),
        };
        let reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "1024".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: TerminalEvidenceScopeInput {
                    manager_id: scope.manager_id.clone(),
                    operation_id: scope.operation_id.clone(),
                    incarnation: scope.incarnation.clone(),
                },
            })
            .await
            .expect("reserve");
        central
            .bind_terminal_evidence_recipient(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind recipient before activation");
        let scan = central
            .start_scan(ScanOptions {
                owner: "scan-owner".to_owned(),
                service_uuids: None,
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                timeout_ms: None,
                ticket: None,
                terminal_evidence_scope: Some(scope),
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
            })
            .await
            .expect("scan starts");
        let joined_scope = || TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "joined-terminal".to_owned(),
            incarnation: "2".to_owned(),
        };
        let joined_reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "1024".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: joined_scope(),
            })
            .await
            .expect("reserve joined scope");
        central
            .bind_terminal_evidence_recipient(
                joined_reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind joined recipient");
        central
            .attach_joined_scan_evidence(JoinedScanEvidenceOptions {
                operation_id: scan.operation_id.clone(),
                scope: joined_scope(),
                scope_utf16le: None,
                terminal_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
                source_stopped: None,
                local_terminal: None,
                owner_lease: None,
            })
            .expect("attach joined scope");
        assert!(central
            .attach_joined_scan_evidence(JoinedScanEvidenceOptions {
                operation_id: scan.operation_id.clone(),
                scope: TerminalEvidenceScopeInput {
                    manager_id: "manager".to_owned(),
                    operation_id: "forged".to_owned(),
                    incarnation: "1".to_owned()
                },
                scope_utf16le: None,
                terminal_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
                source_stopped: None,
                local_terminal: None,
                owner_lease: None,
            })
            .is_err());
        let detached_scope = || TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "detached".to_owned(),
            incarnation: "3".to_owned(),
        };
        let detached = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "1024".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: detached_scope(),
            })
            .await
            .expect("reserve detached");
        central
            .bind_terminal_evidence_recipient(
                detached.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind detached");
        central
            .attach_joined_scan_evidence(JoinedScanEvidenceOptions {
                operation_id: scan.operation_id.clone(),
                scope: detached_scope(),
                scope_utf16le: None,
                terminal_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
                source_stopped: None,
                local_terminal: None,
                owner_lease: None,
            })
            .expect("attach detached");
        central
            .detach_joined_scan_evidence(JoinedScanEvidenceOptions {
                operation_id: scan.operation_id.clone(),
                scope: detached_scope(),
                scope_utf16le: None,
                terminal_operation: None,
                source_stopped: None,
                local_terminal: None,
                owner_lease: None,
            })
            .expect("detach joined");
        central
            .release_terminal_evidence(detached.reservation_id.clone())
            .await
            .expect("release detached reservation");
        central
            .stage_scan_terminated(true, "radio ended".to_owned())
            .await
            .expect("terminal staged");
        let event = loop {
            if let Some(event) = central
                .take_scan_terminal_event()
                .await
                .expect("take terminal")
            {
                break event;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(
            event.operation_id.as_deref(),
            Some(scan.operation_id.as_str())
        );
        let pending = event.terminal_evidence.expect("retained pending evidence");
        let mut joined = event.joined_terminal_evidence.expect("joined evidence");
        assert_eq!(joined.len(), 1);
        let detached_row = central
            .terminal_evidence()
            .as_ref()
            .expect("ledger")
            .staged("scan", "trusted-recipient")
            .expect("staged rows")
            .into_iter()
            .find(|row| row.reservation_id == detached.reservation_id)
            .expect("detached terminal remains recoverable");
        let detached_text = String::from_utf8(detached_row.canonical_bytes).expect("UTF-8");
        assert!(detached_text.contains("owner-released"));
        assert!(!detached_text.contains("radio ended"));
        let joined_pending = joined.pop().expect("joined receipt");
        assert_eq!(
            joined_pending.reservation_id,
            joined_reservation.reservation_id
        );
        let joined_bytes = central
            .terminal_evidence()
            .as_ref()
            .expect("ledger")
            .staged("scan", "trusted-recipient")
            .expect("staged joined")
            .into_iter()
            .find(|record| record.reservation_id == joined_pending.reservation_id)
            .expect("joined reservation staged")
            .canonical_bytes;
        assert!(String::from_utf8(joined_bytes.clone())
            .expect("utf8")
            .contains("joined-terminal"));
        central
            .commit_terminal_evidence(TerminalEvidenceCommitOptions {
                reservation_id: joined_pending.reservation_id,
                digest: terminal_digest_hex(Sha256::digest(&joined_bytes).into()),
                canonical_bytes: Buffer::from(joined_bytes),
            })
            .await
            .expect("commit joined");
        central
            .acknowledge_terminal_evidence(TerminalEvidenceAcknowledgeOptions {
                pending_token: joined_pending.pending_token,
            })
            .expect("ack joined");
        assert_eq!(pending.reservation_id, reservation.reservation_id);
        let bytes = central
            .terminal_evidence()
            .as_ref()
            .expect("ledger")
            .staged("scan", "trusted-recipient")
            .expect("staged before JavaScript receives terminal")
            .into_iter()
            .find(|record| record.reservation_id == pending.reservation_id)
            .expect("the exact reservation was staged")
            .canonical_bytes;
        assert_eq!(
            String::from_utf8(bytes.clone()).expect("canonical UTF-8"),
            "{\"formatVersion\":1,\"scope\":{\"incarnation\":\"1\",\"managerId\":\"manager\",\"operationId\":\"scan-terminal\"},\"terminal\":{\"droppedBytes\":0,\"droppedItems\":0,\"error\":{\"code\":\"scan.start-failed\",\"domain\":\"scan\",\"operation\":\"desktop-rust-core.scan.terminated\",\"platform\":{\"code\":\"scan-terminated\",\"domain\":\"desktop-rust-core\",\"metadata\":{},\"safeMessage\":\"radio ended\"},\"retryability\":\"never\"},\"kind\":\"terminal\",\"reason\":\"source-failed\",\"replacedItems\":0}}"
        );
        let digest = terminal_digest_hex(Sha256::digest(&bytes).into());
        let committed = central
            .commit_terminal_evidence(TerminalEvidenceCommitOptions {
                reservation_id: pending.reservation_id,
                canonical_bytes: Buffer::from(bytes.clone()),
                digest,
            })
            .await
            .expect("commit exact bytes");
        let reference = committed.reference.expect("durable reference");
        central
            .acknowledge_terminal_evidence(TerminalEvidenceAcknowledgeOptions {
                pending_token: pending.pending_token,
            })
            .expect("acknowledge exact retained terminal");
        assert_eq!(
            central
                .retained_scan_terminal_sequences
                .lock()
                .expect("retained sequence lock")
                .len(),
            1,
            "ACK keeps the marker until the broadcast duplicate is observed or lost"
        );
        let read = central
            .read_terminal_evidence(reference, "1024".to_owned())
            .await
            .expect("read committed bytes")
            .canonical_bytes
            .expect("committed bytes");
        assert_eq!(read.to_vec(), bytes);
        assert!(central
            .take_scan_terminal_event()
            .await
            .expect("the broadcast duplicate is skipped")
            .is_none());
        assert!(
            central
                .retained_scan_terminal_sequences
                .lock()
                .expect("retained sequence lock")
                .is_empty(),
            "consuming the duplicate broadcast copy releases its marker"
        );
        central.close().await.expect("close");
        std::fs::remove_dir_all(directory).expect("remove evidence directory");
    }

    #[tokio::test]
    async fn requested_scan_stop_stages_each_attached_scope_before_return() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-stop-terminal-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let central = UbmCentral::open_synthetic(
            "stop-terminal".into(),
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".into()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("4096".into()),
            }),
        )
        .await
        .unwrap();
        let scope = |name: &str| TerminalEvidenceScopeInput {
            manager_id: "manager".into(),
            operation_id: name.into(),
            incarnation: "1".into(),
        };
        for name in ["owner", "joined"] {
            let reservation = central
                .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                    producer: "scan".into(),
                    maximum_bytes: "1024".into(),
                    format_version: 1,
                    scope: scope(name),
                    scope_utf16le: None,
                })
                .await
                .unwrap();
            central
                .bind_terminal_evidence_recipient(reservation.reservation_id, "recipient".into())
                .await
                .unwrap();
        }
        let scan = central
            .start_scan(ScanOptions {
                owner: "owner".into(),
                service_uuids: None,
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                timeout_ms: None,
                ticket: None,
                terminal_evidence_scope: Some(scope("owner")),
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: Some("desktop-rust-core.scan.terminated".into()),
            })
            .await
            .unwrap();
        central
            .attach_joined_scan_evidence(JoinedScanEvidenceOptions {
                operation_id: scan.operation_id.clone(),
                scope: scope("joined"),
                scope_utf16le: None,
                terminal_operation: Some("desktop-rust-core.scan.terminated".into()),
                source_stopped: None,
                local_terminal: None,
                owner_lease: None,
            })
            .unwrap();
        assert_eq!(
            central.stop_scan(scan.operation_id, None).await.unwrap(),
            "stopped"
        );
        let rows = central
            .terminal_evidence()
            .unwrap()
            .staged("scan", "recipient")
            .unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert!(String::from_utf8(row.canonical_bytes)
                .unwrap()
                .contains("owner-released"));
        }
        let event = central.take_scan_terminal_event().await.unwrap().unwrap();
        assert_eq!(event.requested_stop, Some(true));
        assert!(event.terminal_evidence.is_some());
        assert_eq!(event.joined_terminal_evidence.unwrap().len(), 1);
        central.close().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn staged_scan_terminal_survives_process_reopen_before_js_receives_it() {
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-scan-terminal-reopen-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test evidence directory");
        let options = SyntheticOptions {
            pairing_generation: None,
            platform: Some("bluez".to_owned()),
            terminal_evidence_directory: Some(directory.display().to_string()),
            terminal_evidence_max_bytes: Some("4096".to_owned()),
        };
        let scope = TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "scan-reopen".to_owned(),
            incarnation: "1".to_owned(),
        };
        let central = UbmCentral::open_synthetic("scan-reopen-owner".to_owned(), Some(options))
            .await
            .expect("open source central");
        let mut source_terminals = central.central.scan_terminal_events();
        let reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "4096".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: TerminalEvidenceScopeInput {
                    manager_id: scope.manager_id.clone(),
                    operation_id: scope.operation_id.clone(),
                    incarnation: scope.incarnation.clone(),
                },
            })
            .await
            .expect("reserve");
        central
            .bind_terminal_evidence_recipient(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind recipient");
        central
            .start_scan(ScanOptions {
                owner: "scan-reopen-owner".to_owned(),
                service_uuids: None,
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                timeout_ms: None,
                ticket: None,
                terminal_evidence_scope: Some(scope),
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
            })
            .await
            .expect("scan starts");
        central
            .stage_scan_terminated(true, "before restart".to_owned())
            .await
            .expect("terminal source publishes");
        tokio::time::timeout(std::time::Duration::from_secs(1), source_terminals.recv())
            .await
            .expect("source terminal must be processed before restart")
            .expect("source terminal receiver remains open");
        // Deliberately do not take the terminal: source publication must
        // persist it before JS receives any broadcast or pending token.
        central.close().await.expect("source process closes");
        drop(central);

        let reopened = UbmCentral::open_synthetic(
            "scan-reopen-owner".to_owned(),
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".to_owned()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("4096".to_owned()),
            }),
        )
        .await
        .expect("reopen");
        let recovered = reopened
            .recover_terminal_evidence(TerminalEvidenceRecoverOptions {
                producer: "scan".to_owned(),
                recipient: "trusted-recipient".to_owned(),
                lease_id: "reopen-recovery-lease".to_owned(),
            })
            .await
            .expect("recover staged terminal");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].reservation_id, reservation.reservation_id);
        assert_eq!(recovered[0].state, "staged");
        assert!(String::from_utf8(recovered[0].canonical_bytes.to_vec())
            .expect("canonical UTF-8")
            .contains("before restart"));
        reopened.close().await.expect("reopened central closes");
        drop(reopened);
        std::fs::remove_dir_all(directory).expect("remove evidence directory");
    }

    #[test]
    fn conflicting_source_terminal_stage_is_reported_and_does_not_overwrite_evidence() {
        const CHILD_DIRECTORY: &str = "UBM_NAPI_STAGE_FAILURE_FIXTURE_DIRECTORY";
        if let Some(directory) = std::env::var_os(CHILD_DIRECTORY) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("fixture runtime");
            runtime.block_on(conflicting_source_terminal_stage_scenario(
                &std::path::PathBuf::from(directory),
            ));
            return;
        }
        let directory = std::env::temp_dir().join(format!(
            "ubm-napi-scan-terminal-stage-failure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test evidence directory");
        // N-API's process-wide runtime intentionally retains failed evidence.
        // Only process exit guarantees all native handles are closed on Windows.
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "dispatch::tests::conflicting_source_terminal_stage_is_reported_and_does_not_overwrite_evidence",
                "--nocapture",
            ])
            .env(CHILD_DIRECTORY, &directory)
            .output()
            .expect("run retained-evidence child");
        assert!(
            output.status.success(),
            "retained-evidence child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::remove_dir_all(directory).expect("remove evidence directory");
    }

    async fn conflicting_source_terminal_stage_scenario(directory: &std::path::Path) {
        let central = UbmCentral::open_synthetic(
            "scan-stage-failure".to_owned(),
            Some(SyntheticOptions {
                pairing_generation: None,
                platform: Some("bluez".to_owned()),
                terminal_evidence_directory: Some(directory.display().to_string()),
                terminal_evidence_max_bytes: Some("4096".to_owned()),
            }),
        )
        .await
        .expect("open");
        let scope = TerminalEvidenceScopeInput {
            manager_id: "manager".to_owned(),
            operation_id: "scan-stage-failure".to_owned(),
            incarnation: "1".to_owned(),
        };
        let reservation = central
            .reserve_terminal_evidence(TerminalEvidenceReserveOptions {
                producer: "scan".to_owned(),
                maximum_bytes: "4096".to_owned(),
                format_version: 1,
                scope_utf16le: None,
                scope: TerminalEvidenceScopeInput {
                    manager_id: scope.manager_id.clone(),
                    operation_id: scope.operation_id.clone(),
                    incarnation: scope.incarnation.clone(),
                },
            })
            .await
            .expect("reserve");
        central
            .bind_terminal_evidence_recipient(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
            )
            .await
            .expect("bind recipient");
        let earlier = b"earlier immutable staged bytes".to_vec();
        central
            .stage_terminal_evidence(
                reservation.reservation_id.clone(),
                "trusted-recipient".to_owned(),
                Buffer::from(earlier.clone()),
            )
            .await
            .expect("seed conflicting staged bytes");
        central
            .start_scan(ScanOptions {
                owner: "scan-stage-failure".to_owned(),
                service_uuids: None,
                duplicate_policy: None,
                local_name_prefix: None,
                winrt_scanning_mode: None,
                winrt_allow_extended_advertisements: None,
                timeout_ms: None,
                ticket: None,
                terminal_evidence_scope: Some(scope),
                terminal_evidence_scope_utf16le: None,
                terminal_evidence_operation: Some("desktop-rust-core.scan.terminated".to_owned()),
            })
            .await
            .expect("scan starts");
        // A source-stage refusal is still an admitted terminal. Poison the
        // retention failure map at the exact handoff point: recovery must
        // preserve and surface the truthful failure rather than silently
        // publish an ordinary terminal or drop it.
        let failures = Arc::clone(&central.scan_terminal_failures);
        assert!(std::thread::spawn(move || {
            let _guard = failures.lock().expect("failure map lock");
            panic!("intentional retention failure-map poison");
        })
        .join()
        .is_err());
        central
            .stage_scan_terminated(true, "must not overwrite".to_owned())
            .await
            .expect("terminal source publishes");
        let failure = loop {
            match central.take_scan_terminal_event().await {
                Ok(Some(event)) if event.kind == "stage-failed" => break event,
                Ok(None) => tokio::task::yield_now().await,
                Err(error) => panic!("stage failure must be a typed source result: {error}"),
                Ok(Some(event)) => panic!("unexpected scan terminal result: {}", event.kind),
            }
        };
        assert!(
            failure
                .stage_failure
                .as_deref()
                .is_some_and(|message| message.contains("terminal evidence")),
            "{}",
            failure.stage_failure.unwrap_or_default()
        );
        let staged = central
            .terminal_evidence()
            .as_ref()
            .expect("ledger")
            .staged("scan", "trusted-recipient")
            .expect("staged evidence remains readable");
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].canonical_bytes, earlier);
        {
            let pending = central
                .pending_scan_terminals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(
                pending.front().expect("source terminal retained").detail,
                "must not overwrite"
            );
        }
        assert!(central
            .release_terminal_evidence(reservation.reservation_id)
            .await
            .is_err());
        assert!(!central
            .retry_failed_scan_evidence("trusted-recipient".to_owned())
            .expect("retry status")
            .failures
            .is_empty());
        assert_eq!(
            central.close().await.expect("close report").state,
            "release-failed"
        );
        assert!(central.terminal_evidence().is_some());
        drop(central);
    }
}

#[cfg(test)]
#[path = "platform_metadata_transport_522_tests.rs"]
mod platform_metadata_transport_522_tests;
