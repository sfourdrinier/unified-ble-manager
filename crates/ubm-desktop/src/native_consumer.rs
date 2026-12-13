// crates/ubm-desktop/src/native_consumer.rs
//! Bridge-independent consumption of a retained native subscription.
//! A native host holds one handle per subscriber through confirmed stop.
//! The central owns physical subscriptions and merges compatible CCCD claims.
//! No journal, foreign callback, user computation or I/O runs on radio ingress.

mod queue;

use crate::central::{DesktopCentral, OrderedCleanupOutcome, OrderedDelivery};
use crate::ordered_recording::OrderedRecordingDeclaration;
use crate::{DesktopError, OpControl, RadioBoundary};
use queue::Queue;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use ubm_core::central::OperationAdmission;
use ubm_core::contracts::{
    BleErrorCode, BleErrorDomain, MAX_STREAM_BYTE_CAPACITY, MAX_STREAM_ITEM_CAPACITY,
    MAX_TIMEOUT_MS,
};
use ubm_core::ordered_notifications::{Poll, SourceGeneration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimits {
    pub max_items: usize,
    /// Raw bytes. Controls use their separate ordered evidence bounds.
    pub max_bytes: usize,
    pub max_age: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Delivered,
    /// The consumer confirms its own storage barrier through this batch.
    Durable,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow {
    pub values: u64,
    pub bytes: u64,
    pub controls: u64,
}

#[derive(Debug)]
pub struct NativeBatch {
    /// First delivery identity, scoped to this consumer.
    pub id: u64,
    pub deliveries: Vec<OrderedDelivery>,
    pub payload_bytes: usize,
    /// Local transfer overflow immediately preceding the first delivery.
    /// Source losses stay in the ordered record stream in their original units.
    pub gap_before: Overflow,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ConsumerStatus {
    pub source_generation: Option<SourceGeneration>,
    pub accepted: u64,
    pub delivered: u64,
    pub durable: u64,
    pub dropped_values: u64,
    pub dropped_bytes: u64,
    pub dropped_controls: u64,
    pub tail_uncertain: bool,
    pub terminal: bool,
    pub stopping: bool,
    pub released: bool,
}

#[derive(Default)]
struct Source {
    open_result: Option<Result<(), DesktopError>>,
    lease: Option<String>,
    group_acked: bool,
    group_forgotten: bool,
    released: bool,
    // Ownership transfers exactly once even if the central ACK needs retry.
    pending_ack: Option<u64>,
}

#[must_use = "retain this owner until stop reports Released"]
pub struct NativeConsumer<B: RadioBoundary> {
    central: Arc<DesktopCentral<B>>,
    declaration: OrderedRecordingDeclaration,
    limits: BatchLimits,
    id: u64,
    token: u64,
    source: Mutex<Source>,
    queue: Mutex<Queue>,
    ready: Notify,
    retry: Notify,
}

fn invalid(detail: &'static str) -> DesktopError {
    DesktopError::new(
        BleErrorCode::LifecycleInvalidState,
        BleErrorDomain::Gatt,
        "native.consumer",
    )
    .with_detail(detail)
}

impl<B: RadioBoundary> DesktopCentral<B> {
    pub fn native_consumer_supported(&self) -> bool {
        self.boundary().native_consumer_supported()
    }
}

impl<B: RadioBoundary> NativeConsumer<B> {
    /// Register before enabling the radio. Keep this handle even if open fails.
    pub fn reserve(
        central: Arc<DesktopCentral<B>>,
        mut declaration: OrderedRecordingDeclaration,
        limits: BatchLimits,
    ) -> Result<Arc<Self>, DesktopError> {
        if !central.native_consumer_supported() {
            return Err(DesktopError::new(
                BleErrorCode::CapabilityUnsupported,
                BleErrorDomain::Capability,
                "native.consumer.reserve",
            ));
        }
        if declaration.validate().is_err()
            || !(1..=MAX_STREAM_ITEM_CAPACITY).contains(&(limits.max_items as u64))
            || !(1..=MAX_STREAM_BYTE_CAPACITY).contains(&(limits.max_bytes as u64))
            || limits.max_age.is_zero()
            || limits.max_age > Duration::from_millis(MAX_TIMEOUT_MS)
        {
            return Err(DesktopError::new(
                BleErrorCode::ArgumentInvalid,
                BleErrorDomain::Gatt,
                "native.consumer.reserve",
            ));
        }
        for member in &mut declaration.members {
            let path = &member.selector;
            member.selector = DesktopCentral::<B>::selector(
                &path.service_uuid,
                path.service_occurrence,
                path.characteristic_uuid.as_deref(),
                path.characteristic_occurrence,
                None,
                None,
            )?;
        }
        let (id, token) = central.reserve_ordered_recording(&declaration.peer_id)?;
        Ok(Arc::new(Self {
            central,
            declaration,
            limits,
            id,
            token,
            source: Mutex::default(),
            queue: Mutex::default(),
            ready: Notify::new(),
            retry: Notify::new(),
        }))
    }

    pub fn peer_id(&self) -> &str {
        &self.declaration.peer_id
    }

    pub fn collection_id(&self) -> u64 {
        self.id
    }

    pub async fn status(&self) -> ConsumerStatus {
        self.queue.lock().await.status.clone()
    }

    /// Open and stop are owned by the host even if the requesting future is
    /// dropped after dispatch. A repeated open returns the original result.
    pub async fn open(self: &Arc<Self>, ctl: OpControl) -> Result<(), DesktopError> {
        self.open_checked(ctl, None).await
    }

    /// When an adapter keeps a reusable lease name, pin the admission that
    /// authorized reservation across disconnect and same-name reacquisition.
    pub async fn open_admitted(
        self: &Arc<Self>,
        ctl: OpControl,
        admission: OperationAdmission,
    ) -> Result<(), DesktopError> {
        self.open_checked(ctl, Some(admission)).await
    }

    async fn open_checked(
        self: &Arc<Self>,
        ctl: OpControl,
        admission: Option<OperationAdmission>,
    ) -> Result<(), DesktopError> {
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let mut source = owner.source.lock().await;
            if owner.queue.lock().await.status.stopping {
                return Err(invalid("consumer is stopping"));
            }
            if let Some(result) = &source.open_result {
                return result.clone();
            }
            let result = owner.open_owned(&mut source, ctl, admission.as_ref()).await;
            source.open_result = Some(result.clone());
            result
        })
        .await
        .map_err(|_| invalid("native open worker failed"))?
    }

    async fn open_owned(
        self: &Arc<Self>,
        source: &mut Source,
        mut ctl: OpControl,
        admission: Option<&OperationAdmission>,
    ) -> Result<(), DesktopError> {
        let d = &self.declaration;
        let wake = self
            .central
            .ordered_recording_wake(&d.peer_id, self.id, self.token)
            .await?;
        let lease = ctl.connection_lease().ok_or_else(|| {
            DesktopError::new(
                BleErrorCode::OwnershipDenied,
                BleErrorDomain::Connection,
                "native.consumer.open",
            )
        })?;
        {
            let retained = format!("native-consumer-{}", self.id);
            self.central
                .retain_admitted_connection_lease(
                    &d.peer_id,
                    lease,
                    &retained,
                    &d.connection_generation,
                    admission,
                )
                .await?;
            source.lease = Some(retained.clone());
            ctl = ctl.with_connection_lease(retained);
        }
        let result = self
            .central
            .open_ordered_recording(
                &d.peer_id,
                self.id,
                self.token,
                &d.connection_generation,
                &d.database_generation,
                &d.claims(self.id),
                d.max_items,
                d.max_bytes,
                d.max_controls,
                ctl,
            )
            .await;
        let worker = Arc::clone(self);
        tokio::spawn(async move {
            worker.drive(wake).await;
        });
        self.observe_generation().await?;
        result
    }

    async fn observe_generation(&self) -> Result<(), DesktopError> {
        if self.queue.lock().await.status.source_generation.is_some() {
            return Ok(());
        }
        let generation = self
            .central
            .ordered_recording_source_generation(&self.declaration.peer_id, self.id, self.token)
            .await?;
        self.queue.lock().await.status.source_generation = generation;
        Ok(())
    }

    async fn drive(self: Arc<Self>, wake: Arc<Notify>) {
        loop {
            let notification = wake.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            let mut source = self.source.lock().await;
            if source.group_acked || source.released {
                return;
            }
            let result = self.transfer(&mut source).await;
            drop(source);
            match result {
                Ok(true) => {
                    self.ready.notify_waiters();
                    if self.queue.lock().await.status.terminal {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
                Ok(false) => tokio::select! {
                    _ = &mut notification => {},
                    _ = self.retry.notified() => {},
                },
                Err(error) => {
                    self.queue.lock().await.error = Some(error);
                    self.ready.notify_waiters();
                    self.retry.notified().await;
                }
            }
        }
    }

    async fn transfer(&self, source: &mut Source) -> Result<bool, DesktopError> {
        let peer = &self.declaration.peer_id;
        if source.pending_ack.is_none() {
            let delivery = self
                .central
                .poll_ordered_recording(peer, self.id, self.token)
                .await?;
            let Some(id) = delivery.delivery_id else {
                return match delivery.poll {
                    Poll::Empty => Ok(false),
                    _ => Err(invalid("ordered source closed without a terminal")),
                };
            };
            // The source may have settled after a timed-out Open.
            self.observe_generation().await?;
            self.queue
                .lock()
                .await
                .admit(delivery, &self.declaration, self.limits);
            source.pending_ack = Some(id);
        }
        let id = source
            .pending_ack
            .ok_or_else(|| invalid("missing source receipt"))?;
        self.central
            .acknowledge_ordered_recording(peer, self.id, self.token, id)
            .await?;
        source.pending_ack = None;
        self.queue.lock().await.error = None;
        Ok(true)
    }

    /// Wait up to the batch age for a prefix. Cancellation takes no records.
    /// Until acknowledged, all readers of this handle see the same batch.
    pub async fn prepare(&self) -> Result<Option<Arc<NativeBatch>>, DesktopError> {
        let until = Instant::now() + self.limits.max_age;
        loop {
            let ready = self.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            let deadline = {
                let mut queue = self.queue.lock().await;
                let deadline = queue.deadline(until, self.limits);
                match queue.prepare(self.limits, deadline) {
                    Err(error) => {
                        self.retry.notify_one();
                        return Err(error);
                    }
                    Ok(Some(batch)) => return Ok(Some(batch)),
                    Ok(None)
                        if queue.status.terminal
                            || queue.status.stopping
                            || Instant::now() >= until =>
                    {
                        return Ok(None);
                    }
                    Ok(None) => deadline,
                }
            };
            tokio::select! {
                _ = &mut ready => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }

    pub async fn acknowledge(&self, batch_id: u64, progress: Progress) -> Result<(), DesktopError> {
        self.queue.lock().await.acknowledge(batch_id, progress)
    }

    /// Fence admission, keep the admitted prefix readable, then retry only
    /// outstanding cleanup. No consumer callback is needed to release a lock.
    pub async fn stop(
        self: &Arc<Self>,
        ctl: OpControl,
    ) -> Result<OrderedCleanupOutcome, DesktopError> {
        let owner = Arc::clone(self);
        tokio::spawn(async move { owner.stop_owned(ctl).await })
            .await
            .map_err(|_| invalid("native cleanup worker failed"))?
    }

    async fn stop_owned(&self, ctl: OpControl) -> Result<OrderedCleanupOutcome, DesktopError> {
        use OrderedCleanupOutcome::*;
        let mut source = self.source.lock().await;
        if source.released {
            return Ok(Released);
        }
        self.queue.lock().await.status.stopping = true;
        self.ready.notify_waiters();
        self.retry.notify_one();
        let peer = &self.declaration.peer_id;
        if !source.group_acked {
            let cleanup = self
                .central
                .retry_ordered_recording_cleanup(peer, self.id, self.token, ctl)
                .await?;
            self.observe_generation().await?;
            if cleanup != Released {
                return Ok(cleanup);
            }
            let queue = self.queue.lock().await;
            if !queue.drained()
                || source.pending_ack.is_some()
                || (queue.status.source_generation.is_some() && !queue.status.terminal)
            {
                return Ok(PendingDrain);
            }
            drop(queue);
            self.central
                .acknowledge_ordered_recording_batch(peer, self.id, self.token)
                .await?;
            source.group_acked = true;
        }
        if !source.group_forgotten {
            self.central.forget_ordered_batch(peer, self.id).await?;
            source.group_forgotten = true;
        }
        if let Some(lease) = &source.lease {
            self.central
                .release_connection_lease(peer, lease, OpControl::budget_ms(5000))
                .await?;
            source.lease = None;
        }
        source.released = true;
        self.queue.lock().await.status.released = true;
        Ok(Released)
    }
}
