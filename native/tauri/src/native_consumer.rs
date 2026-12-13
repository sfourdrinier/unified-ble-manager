// native/tauri/src/native_consumer.rs
//! Trusted Rust subscriptions. There is no IPC command or renderer handle.
//! The dispatcher retains one connection scope per peer across renderer
//! reloads. Each consumer has its own bounded core queue and stop receipt.

use super::{btleplug_runtime, BtleplugDispatcher};
pub use crate::desktop_core::CoreSelector;
use crate::desktop_core::{CoreAuthority, CoreFuture};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::Mutex;
use ubm_core::contracts::{BleErrorCode, BleErrorDomain};
use ubm_desktop::{native_consumer::NativeConsumer, DesktopCentral, RadioBoundary};

pub use ubm_core::ordered_notifications::{Poll, Record};
pub use ubm_desktop::{
    central::OrderedCleanupOutcome,
    native_consumer::{BatchLimits, ConsumerStatus, NativeBatch, Progress},
    ordered_recording::{OrderedRecordingDeclaration, OrderedRecordingMember},
    CharacteristicRead, ConnectionHandle, DesktopError, DiscoveryReport, OpControl, PathSelector,
};

/// A type-erased core owner, already scoped to the native peer lease.
/// Call stop even after a failed open. Drain and acknowledge any retained
/// batches while stop is pending, then retry stop until it returns Released.
pub trait NativeSubscription: Send + Sync {
    fn collection_id(&self) -> u64;
    fn open(&self, ctl: OpControl) -> CoreFuture<'_, ()>;
    fn prepare(&self) -> CoreFuture<'_, Option<Arc<NativeBatch>>>;
    fn acknowledge(&self, id: u64, progress: Progress) -> CoreFuture<'_, ()>;
    fn stop(&self, ctl: OpControl) -> CoreFuture<'_, OrderedCleanupOutcome>;
    fn status(&self) -> Pin<Box<dyn Future<Output = ConsumerStatus> + Send + '_>>;
}

struct Subscription<B: RadioBoundary> {
    core: Arc<NativeConsumer<B>>,
    lease: String,
}

pub(crate) fn reserve<B: RadioBoundary>(
    central: DesktopCentral<B>,
    lease: &str,
    declaration: OrderedRecordingDeclaration,
    limits: BatchLimits,
) -> Result<Arc<dyn NativeSubscription>, DesktopError> {
    Ok(Arc::new(Subscription {
        core: NativeConsumer::reserve(Arc::new(central), declaration, limits)?,
        lease: lease.to_owned(),
    }))
}

fn invalid(detail: &'static str) -> DesktopError {
    DesktopError::new(
        BleErrorCode::LifecycleInvalidState,
        BleErrorDomain::Connection,
        "tauri.native-connection",
    )
    .with_detail(detail)
}

// Opening starts a retained pump. It and native lease transitions outlive
// the requesting future, even if a Tauri command waiting for it disappears.
async fn owned<T: Send + 'static>(
    task: impl Future<Output = Result<T, DesktopError>> + Send + 'static,
) -> Result<T, DesktopError> {
    btleplug_runtime()
        .spawn(task)
        .await
        .map_err(|_| invalid("native owner task failed"))?
}

impl<B: RadioBoundary> NativeSubscription for Subscription<B> {
    fn collection_id(&self) -> u64 {
        self.core.collection_id()
    }
    fn open(&self, ctl: OpControl) -> CoreFuture<'_, ()> {
        let core = self.core.clone();
        let control = ctl.with_connection_lease(self.lease.clone());
        Box::pin(owned(async move { core.open(control).await }))
    }
    fn prepare(&self) -> CoreFuture<'_, Option<Arc<NativeBatch>>> {
        Box::pin(self.core.prepare())
    }
    fn acknowledge(&self, id: u64, progress: Progress) -> CoreFuture<'_, ()> {
        Box::pin(self.core.acknowledge(id, progress))
    }
    fn stop(&self, ctl: OpControl) -> CoreFuture<'_, OrderedCleanupOutcome> {
        let core = self.core.clone();
        Box::pin(owned(async move { core.stop(ctl).await }))
    }
    fn status(&self) -> Pin<Box<dyn Future<Output = ConsumerStatus> + Send + '_>> {
        Box::pin(self.core.status())
    }
}

#[derive(Default)]
struct Lease {
    connected: bool,
    closing: bool,
    consumers: HashMap<u64, Arc<dyn NativeSubscription>>,
}

impl Lease {
    // Only the core's confirmed release retires ownership, including when
    // the acknowledgement was lost. No queue drain or callback is awaited.
    async fn reap(&mut self) {
        let mut released = Vec::new();
        for (&id, consumer) in &self.consumers {
            if consumer.status().await.released {
                released.push(id);
            }
        }
        for id in released {
            self.consumers.remove(&id);
        }
    }
}

/// One trusted host connection scope. A renderer can join the physical link
/// under a different lease but cannot address this owner. Close explicitly
/// before final dispatcher shutdown, including after connection failure.
pub struct NativeConnection {
    authority: Arc<dyn CoreAuthority>,
    peer: String,
    lease: String,
    state: Mutex<Lease>,
    closed: AtomicBool,
}

pub(super) type Owners = HashMap<String, Arc<NativeConnection>>;

pub(super) fn active(owners: &mut Owners) -> usize {
    owners.retain(|_, owner| !owner.closed.load(Ordering::Acquire));
    owners.len()
}

impl BtleplugDispatcher {
    /// Whether this dispatcher can feed ordered native consumers.
    pub async fn native_consumer_supported(&self) -> Result<bool, serde_json::Value> {
        self.ensure_authority()
            .await
            .map(|authority| authority.native_consumer_supported())
            .map_err(|e| e.normalized_error().into_wire())
    }

    /// Obtain or recover the same native lease, independently of which
    /// webviews exist. Use a peer id from this dispatcher's radio.
    pub async fn native_connection(
        &self,
        peer: &str,
    ) -> Result<Arc<NativeConnection>, serde_json::Value> {
        let mut owners = self.authority_shutdown_admission.lock().await;
        if peer.is_empty() {
            return Err(super::DispatchError::new(
                BleErrorCode::ArgumentInvalid,
                "connection",
                "tauri.native-connection",
            )
            .normalized_error()
            .into_wire());
        }
        let authority = self
            .ensure_authority()
            .await
            .map_err(|e| e.normalized_error().into_wire())?;
        if !authority.native_consumer_supported() {
            return Err(super::DispatchError::new(
                BleErrorCode::CapabilityUnsupported,
                "capability",
                "tauri.native-connection",
            )
            .normalized_error()
            .into_wire());
        }
        if active(&mut owners) >= ubm_core::central::LE_CONNECTION_HANDLE_SPACE
            && !owners.contains_key(peer)
        {
            return Err(super::DispatchError::new(
                BleErrorCode::StreamQuota,
                "stream",
                "tauri.native-connection",
            )
            .normalized_error()
            .into_wire());
        }
        Ok(Arc::clone(owners.entry(peer.to_owned()).or_insert_with(
            || {
                Arc::new(NativeConnection {
                    authority,
                    peer: peer.to_owned(),
                    lease: self.internal_id("native-lease"),
                    state: Mutex::default(),
                    closed: AtomicBool::new(false),
                })
            },
        )))
    }
}

impl NativeConnection {
    /// Only one connect or close may be outstanding on this owner. Consume the
    /// close receipt before requesting a new lease after a link loss.
    pub async fn connect(
        self: &Arc<Self>,
        ctl: OpControl,
    ) -> Result<ConnectionHandle, DesktopError> {
        let owner = self.clone();
        owned(async move {
            let mut state = owner
                .state
                .try_lock()
                .map_err(|_| invalid("native connection busy"))?;
            if state.connected || state.closing {
                return Err(invalid("connection already opened or closing"));
            }
            let handle = owner
                .authority
                .connect(&owner.peer, &owner.lease, ctl)
                .await?;
            state.connected = true;
            Ok(handle)
        })
        .await
    }

    pub async fn discover(&self, ctl: OpControl) -> Result<DiscoveryReport, DesktopError> {
        self.authority.discover(&self.peer, &self.lease, ctl).await
    }

    pub async fn read(
        &self,
        selector: &CoreSelector,
        ctl: OpControl,
    ) -> Result<CharacteristicRead, DesktopError> {
        self.authority
            .read(
                &self.peer,
                selector,
                ctl.with_connection_lease(self.lease.clone()),
            )
            .await
    }

    pub async fn write(
        &self,
        selector: &CoreSelector,
        value: Vec<u8>,
        mode: &str,
        ctl: OpControl,
    ) -> Result<(), DesktopError> {
        self.authority
            .write(
                &self.peer,
                selector,
                value,
                mode,
                ctl.with_connection_lease(self.lease.clone()),
            )
            .await
    }

    /// Register before enabling notifications. The core validates both
    /// connection and discovery generations when opening.
    pub async fn reserve(
        &self,
        declaration: OrderedRecordingDeclaration,
        limits: BatchLimits,
    ) -> Result<Arc<dyn NativeSubscription>, DesktopError> {
        if declaration.peer_id != self.peer {
            return Err(DesktopError::new(
                BleErrorCode::OwnershipDenied,
                BleErrorDomain::Connection,
                "tauri.native-consumer.reserve",
            ));
        }
        let mut state = self.state.lock().await;
        if !state.connected || state.closing {
            return Err(invalid("native connection is not active"));
        }
        state.reap().await;
        let consumer = self
            .authority
            .reserve_native_consumer(&self.lease, declaration, limits)?;
        state
            .consumers
            .insert(consumer.collection_id(), consumer.clone());
        Ok(consumer)
    }

    pub async fn consumer(&self, id: u64) -> Option<Arc<dyn NativeSubscription>> {
        self.state.lock().await.consumers.get(&id).cloned()
    }

    /// A failed release keeps the same lease available for retry. Success
    /// releases this owner only. Other connection owners can keep the link.
    pub async fn close(self: &Arc<Self>, ctl: OpControl) -> Result<(), DesktopError> {
        let owner = self.clone();
        owned(async move {
            let mut state = owner
                .state
                .try_lock()
                .map_err(|_| invalid("native connection busy"))?;
            if owner.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            state.reap().await;
            if !state.consumers.is_empty() {
                return Err(invalid(
                    "stop and drain native subscriptions before closing",
                ));
            }
            state.closing = true;
            if state.connected {
                owner
                    .authority
                    .disconnect(&owner.peer, &owner.lease, ctl)
                    .await?;
            }
            owner.closed.store(true, Ordering::Release);
            Ok(())
        })
        .await
    }
}
