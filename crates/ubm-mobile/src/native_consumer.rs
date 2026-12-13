// crates/ubm-mobile/src/native_consumer.rs
//! Trusted native session control. Never dispatched by the RN operation table.
use super::*;
use serde_json::json;
use std::time::Duration;
use ubm_core::contracts::{MAX_STREAM_BYTE_CAPACITY, MAX_STREAM_ITEM_CAPACITY};
use ubm_core::ordered_notifications::SourceGeneration;
use ubm_desktop::central::OrderedCleanupOutcome;
use ubm_desktop::native_consumer::{
    BatchLimits, ConsumerStatus, NativeBatch, NativeConsumer, Progress,
};
use ubm_desktop::ordered_recording::OrderedRecordingDeclaration;

type Consumer = NativeConsumer<crate::ForeignRadio>;
const OP: &str = "native.consumer";

// A large batch can span multiple bounded mobile replies. Cache only
// that case, under the same fence that orders prepared replies and stop.
type Fragments = Option<(u64, String)>;

struct Entry {
    handle: Arc<Consumer>,
    declaration: Value,
    limits: BatchLimits,
    lease: OwnedLease,
    reply: Arc<tokio::sync::Mutex<Fragments>>,
}

#[derive(Default)]
pub(super) struct Registry {
    entries: HashMap<u64, Entry>,
    highest: u64,
}

fn denied() -> DesktopError {
    error(BleErrorCode::OwnershipDenied, BleErrorDomain::Gatt, OP)
}

fn status(value: ConsumerStatus) -> Value {
    let generation = match value.source_generation {
        Some(SourceGeneration::Counter(id)) => json!({"kind":"counter","value":id.to_string()}),
        Some(SourceGeneration::Opaque(id)) => json!({"kind":"opaque","value":id}),
        None => Value::Null,
    };
    json!({"sourceGeneration":generation,"accepted":value.accepted.to_string(),
        "delivered":value.delivered.to_string(),"durable":value.durable.to_string(),
        "droppedValues":value.dropped_values.to_string(),"droppedBytes":value.dropped_bytes.to_string(),
        "droppedControls":value.dropped_controls.to_string(),"tailUncertain":value.tail_uncertain,
        "terminal":value.terminal,"stopping":value.stopping,"released":value.released})
}

fn batch(value: &NativeBatch) -> Result<String, DesktopError> {
    use ubm_core::ordered_notifications::Poll;
    use ubm_desktop::ordered_wire::{encode_versioned, value_parts};
    let mut records = Vec::with_capacity(value.deliveries.len());
    for delivery in &value.deliveries {
        let record = match &delivery.poll {
            Poll::Record(record @ ubm_core::ordered_notifications::Record::Value { .. }) => {
                let (mut fields, bytes) = value_parts(record).ok_or_else(ordered_encoding_error)?;
                fields["bytesB64"] = Value::String(wire::encode_base64(bytes));
                fields
            }
            poll => encode_versioned(poll.clone(), 2).ok_or_else(ordered_encoding_error)?,
        };
        let mut item = json!({"deliveryId":delivery.delivery_id.map(|id|id.to_string())});
        item["record"] = record;
        records.push(item);
    }
    let gap = value.gap_before;
    let mut body = json!({"batchId":value.id.to_string(),"payloadBytes":value.payload_bytes,
        "gapBefore":{"values":gap.values.to_string(),"bytes":gap.bytes.to_string(),"controls":gap.controls.to_string()}});
    body["deliveries"] = Value::Array(records);
    Ok(wire::ok_envelope(body))
}

fn page(encoded: &str, batch_id: u64, offset: usize) -> Result<String, DesktopError> {
    if offset >= encoded.len() {
        return Err(wire::invalid("offset"));
    }
    let end = encoded
        .len()
        .min(offset.saturating_add(ubm_core::contracts::MAX_OPERATION_BYTES as usize));
    Ok(wire::ok_envelope(
        json!({"batchId":batch_id.to_string(), "offset":offset,
        "totalBytes":encoded.len(), "chunkB64":wire::encode_base64(&encoded.as_bytes()[offset..end])}),
    ))
}

impl MobileSession {
    pub(crate) fn has_native_consumers(&self) -> bool {
        !lock(&self.state.native_consumers).entries.is_empty()
    }

    /// Native-only, versioned request. The process runtime owns dispatch even
    /// when a completion is lost. The caller retains its monotonically issued
    /// key until forget, so a lost registration result cannot create a second owner.
    pub fn native_consumer(&self, request_json: &str, completion: Completion) {
        let received = Instant::now();
        let args = match wire::parse_args(OP, request_json) {
            Ok(args) => args,
            Err(err) => return completion(wire::error_envelope(&err, None)),
        };
        let session = self.clone();
        self.host.runtime.spawn(async move {
            // Keep a prepared batch fenced through handoff to the binding's
            // serial reply queue. No late data may overtake Released.
            let mut reply = None;
            let result = session.native_command(args, received, &mut reply).await;
            completion(match result {
                Ok(value) => value,
                Err(err) => wire::error_envelope(&err, None),
            });
            drop(reply);
        });
    }

    async fn native_command(
        &self,
        args: Args,
        received: Instant,
        reply: &mut Option<tokio::sync::OwnedMutexGuard<Fragments>>,
    ) -> Result<String, DesktopError> {
        if args.integer("version", wire::MAX_SAFE_INTEGER)? != 1 {
            return Err(error(
                BleErrorCode::ProtocolIncompatible,
                BleErrorDomain::Core,
                OP,
            ));
        }
        if lock(&self.state.admission).closing
            || (self.host.is_shut_down()
                && matches!(
                    args.get_raw("action").and_then(Value::as_str),
                    Some("reserve" | "open" | "capabilities")
                ))
        {
            return Err(error(
                BleErrorCode::LifecycleDestroyed,
                BleErrorDomain::Core,
                OP,
            ));
        }
        let action = args.one_of(
            "action",
            &[
                "capabilities",
                "reserve",
                "open",
                "prepare",
                "increase-capacity",
                "ack",
                "status",
                "stop",
                "forget",
            ],
        )?;
        let keys = ["version", "action", "key"];
        match action {
            "capabilities" => {
                args.exact(&["version", "action"], &[])?;
                return Ok(wire::ok_envelope(
                    json!({"version":1,"ordered":self.host.central.native_consumer_supported(),"acknowledgement":["delivered","durable"]}),
                ));
            }
            "reserve" => args.exact(
                &[
                    "version",
                    "action",
                    "key",
                    "declaration",
                    "maxItems",
                    "maxBytes",
                    "maxAgeMs",
                ],
                &[],
            )?,
            "open" | "stop" => args.exact(&keys, &["budgetMs"])?,
            "increase-capacity" => args.exact(&["version", "action", "key", "maxBytes"], &[])?,
            "prepare" if args.get_raw("offset").is_some() => {
                args.exact(&["version", "action", "key", "batchId", "offset"], &[])?
            }
            "ack" => args.exact(&["version", "action", "key", "batchId", "progress"], &[])?,
            _ => args.exact(&keys, &[])?,
        }
        let id = args.decimal_u64("key")?;
        if id == 0 {
            return Err(wire::invalid("key"));
        }
        if action == "reserve" {
            let _guard = self.state.release_guard.lock().await;
            if lock(&self.state.admission).closing || self.host.is_shut_down() {
                return Err(error(
                    BleErrorCode::LifecycleDestroyed,
                    BleErrorDomain::Core,
                    OP,
                ));
            }
            return self.reserve_consumer(id, &args).map(wire::ok_envelope);
        }
        let (owner, lease, reply_gate) = {
            let registry = lock(&self.state.native_consumers);
            let Some(entry) = registry.entries.get(&id) else {
                if action == "forget" && id <= registry.highest {
                    return Ok(wire::ok_envelope(Value::Null));
                }
                return Err(denied());
            };
            (
                Arc::clone(&entry.handle),
                entry.lease.clone(),
                Arc::clone(&entry.reply),
            )
        };
        match action {
            "open" => {
                let control = OpControl::new(budget(&args, received)?, OpTicket::default())
                    .with_connection_lease(lease.name);
                owner.open_admitted(control, lease.admission).await?;
                Ok(status(owner.status().await))
            }
            "increase-capacity" => {
                let max_bytes = args.integer("maxBytes", MAX_STREAM_BYTE_CAPACITY)? as usize;
                let ingress = self.native_ingress(&owner).await?.ok_or_else(denied)?;
                let previous = ingress
                    .grow(
                        crate::host::ordered_batch::IngressOwner::Native(&owner),
                        max_bytes,
                    )
                    .await?;
                Ok(
                    json!({"previousMaxBytes":previous, "maxBytes":max_bytes, "maximumMaxBytes":MAX_STREAM_BYTE_CAPACITY}),
                )
            }
            "prepare" => {
                let cache = reply.insert(reply_gate.try_lock_owned().map_err(|_| {
                    error(
                        BleErrorCode::LifecycleInvalidState,
                        BleErrorDomain::Gatt,
                        OP,
                    )
                    .with_detail("native batch preparation in progress")
                })?);
                let offset = args.opt_integer("offset", u32::MAX.into())?;
                let id = offset.map(|_|args.decimal_u64("batchId")).transpose()?;
                match owner.prepare().await? {
                    None if id.is_some() => Err(wire::invalid("batchId")),
                    None => match self
                        .native_ingress(&owner)
                        .await?
                        .and_then(|source| source.refusal())
                    {
                        Some(error) => Err(error),
                        None => Ok(Value::Null),
                    },
                    Some(value) => {
                        if id.is_some_and(|requested| requested != value.id) {
                            return Err(wire::invalid("batchId"));
                        }
                        if let Some((current, encoded)) = cache.as_ref()
                            && *current == value.id {
                            return page(encoded, *current, offset.unwrap_or(0) as usize);
                        }
                        **cache = None;
                        let encoded = batch(&value)?;
                        if encoded.len() <= wire::MAX_WIRE_TEXT_BYTES {
                            if offset.is_some() { return Err(wire::invalid("offset")); }
                            return Ok(encoded);
                        }
                        let first = page(&encoded, value.id, offset.unwrap_or(0) as usize)?;
                        **cache = Some((value.id, encoded));
                        return Ok(first);
                    },
                }
            }
            "ack" => {
                let progress = match args.one_of("progress", &["delivered", "durable"])? {
                    "durable" => Progress::Durable,
                    _ => Progress::Delivered,
                };
                let id = args.decimal_u64("batchId")?;
                owner.acknowledge(id, progress).await?;
                if let Ok(mut cache) = reply_gate.try_lock()
                    && cache.as_ref().is_some_and(|(batch, _)| *batch == id)
                {
                    *cache = None;
                }
                Ok(Value::Null)
            }
            "status" => {
                let mut snapshot = owner.status().await;
                snapshot.released &= reply_gate.try_lock().is_ok();
                Ok(status(snapshot))
            }
            "stop" => {
                let control = OpControl::new(budget(&args, received)?, OpTicket::default());
                Ok(Value::from(match owner.stop(control).await? {
                    OrderedCleanupOutcome::Released if reply_gate.try_lock().is_err() => {
                        "pending-drain"
                    }
                    OrderedCleanupOutcome::Released => "released",
                    OrderedCleanupOutcome::PendingSource => "pending-source",
                    OrderedCleanupOutcome::PendingDrain => "pending-drain",
                }))
            }
            "forget" => {
                if !owner.status().await.released || reply_gate.try_lock().is_err() {
                    return Err(error(
                        BleErrorCode::LifecycleInvalidState,
                        BleErrorDomain::Cleanup,
                        OP,
                    ));
                }
                lock(&self.state.native_consumers).entries.remove(&id);
                Ok(Value::Null)
            }
            _ => Err(wire::invalid("action")),
        }.map(wire::ok_envelope)
    }

    async fn native_ingress(
        &self,
        owner: &Consumer,
    ) -> Result<Option<Arc<crate::host::ordered_batch::OrderedBatchConsumer>>, DesktopError> {
        if owner.status().await.released {
            return Ok(None);
        }
        let lease = self
            .host
            .central
            .ordered_batch_source_lease(owner.peer_id(), owner.collection_id())
            .await?;
        Ok(lease.and_then(|lease| self.host.ordered_consumer_for_lease(&lease)))
    }

    fn reserve_consumer(&self, id: u64, args: &Args) -> Result<Value, DesktopError> {
        let context = args
            .get_raw("declaration")
            .ok_or_else(|| wire::invalid("declaration"))?;
        let declaration = OrderedRecordingDeclaration::from_context(context)
            .map_err(|_| wire::invalid("declaration"))?;
        let limits = BatchLimits {
            max_items: args.integer("maxItems", MAX_STREAM_ITEM_CAPACITY)? as usize,
            max_bytes: args.integer("maxBytes", MAX_STREAM_BYTE_CAPACITY)? as usize,
            max_age: Duration::from_millis(args.integer("maxAgeMs", MAX_TIMEOUT_MS)?),
        };
        let mut registry = lock(&self.state.native_consumers);
        let receipt =
            |handle: &Consumer| json!({"collectionId":handle.collection_id().to_string()});
        if let Some(entry) = registry.entries.get(&id) {
            return if entry.declaration == *context && entry.limits == limits {
                Ok(receipt(&entry.handle))
            } else {
                Err(denied())
            };
        }
        if id <= registry.highest {
            return Err(denied());
        }
        if registry.entries.len() >= crate::ordered_owners::MAX_OWNERS {
            return Err(error(
                BleErrorCode::LifecycleInvalidState,
                BleErrorDomain::Gatt,
                OP,
            )
            .with_detail("native consumer capacity reached"));
        }
        let lease = lock(&self.state.leases)
            .get(&declaration.peer_id)
            .cloned()
            .ok_or_else(denied)?;
        let handle = Consumer::reserve(Arc::new(self.host.central.clone()), declaration, limits)?;
        let result = receipt(&handle);
        registry.entries.insert(
            id,
            Entry {
                handle,
                declaration: context.clone(),
                limits,
                lease,
                reply: Arc::default(),
            },
        );
        registry.highest = id;
        Ok(result)
    }
}
