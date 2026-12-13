// crates/ubm-desktop/src/native_consumer/queue.rs
//! Single-producer transfer from the ordered source into a retained host batch.

use super::*;
use std::collections::VecDeque;
use tokio::time::Instant;
use ubm_core::ordered_notifications::{Record, observation_size};

struct Item {
    delivery: OrderedDelivery,
    arrived: Instant,
    gap: Overflow,
}

fn payload(poll: &Poll) -> Option<usize> {
    match poll {
        Poll::Record(Record::Value { value, .. }) => Some(value.len()),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Queue {
    items: VecDeque<Item>,
    gap_count: usize,
    values: usize,
    controls: usize,
    evidence_bytes: usize,
    bytes: usize,
    gap: Overflow,
    pending: Option<Arc<NativeBatch>>,
    last_ack: Option<(u64, Progress)>,
    pub status: ConsumerStatus,
    pub error: Option<DesktopError>,
}

impl Queue {
    /// Count dropped *deliveries*, never infer a count of missing sensor
    /// samples from a lost control. A terminal always has its own slot.
    pub fn admit(
        &mut self,
        delivery: OrderedDelivery,
        d: &OrderedRecordingDeclaration,
        limits: BatchLimits,
    ) {
        match &delivery.poll {
            Poll::Terminal(terminal) => {
                self.status.terminal = true;
                self.status.tail_uncertain |= terminal.tail_uncertain;
            }
            Poll::Record(Record::Value { value, .. }) => {
                let bytes = value.len();
                if self.values == d.max_items
                    || bytes > limits.max_bytes
                    || self.bytes + bytes > d.max_bytes
                {
                    self.gap.values += 1;
                    self.gap.bytes += bytes as u64;
                    self.status.dropped_values += 1;
                    self.status.dropped_bytes += bytes as u64;
                    return;
                }
                self.values += 1;
                self.bytes += bytes;
            }
            Poll::Record(record) => {
                let evidence = observation_size(record);
                if self.controls == d.max_controls || evidence > d.max_bytes - self.evidence_bytes {
                    self.gap.controls += 1;
                    self.status.dropped_controls += 1;
                    self.status.tail_uncertain = true;
                    return;
                }
                if let Record::FailureObservation { tail_uncertain, .. } = record {
                    self.status.tail_uncertain |= tail_uncertain;
                }
                self.controls += 1;
                self.evidence_bytes += evidence;
            }
            _ => unreachable!("only retained deliveries are admitted"),
        }
        self.status.accepted += 1;
        self.gap_count += usize::from(self.gap != Overflow::default());
        self.items.push_back(Item {
            delivery,
            arrived: Instant::now(),
            gap: std::mem::take(&mut self.gap),
        });
    }

    pub fn drained(&self) -> bool {
        self.items.is_empty() && self.pending.is_none()
    }

    // One batch held by the consumer in addition to the bounded queue.
    // Never split a delivery or move a gap across an admitted record.
    pub fn prepare(
        &mut self,
        limits: BatchLimits,
        deadline: Instant,
    ) -> Result<Option<Arc<NativeBatch>>, DesktopError> {
        if let Some(batch) = &self.pending {
            return Ok(Some(Arc::clone(batch)));
        }
        if self.items.is_empty() {
            return self.error.clone().map_or(Ok(None), Err);
        }
        // With no interior gap, counters decide whether the entire queue
        // is still partial. Only walk records when extracting a batch.
        let first = &self.items[0];
        if self.gap_count == usize::from(first.gap != Overflow::default())
            && self.items.len() < limits.max_items
            && self.bytes < limits.max_bytes
            && !self.status.stopping
            && !self.status.terminal
            && self.error.is_none()
            && Instant::now() < deadline
        {
            return Ok(None);
        }
        let mut count = 0;
        let mut bytes = 0;
        for item in &self.items {
            let size = payload(&item.delivery.poll).unwrap_or(0);
            if count == limits.max_items
                || bytes + size > limits.max_bytes
                || (count > 0 && item.gap != Overflow::default())
            {
                break;
            }
            count += 1;
            bytes += size;
        }
        let gap_before = first.gap;
        let id = first
            .delivery
            .delivery_id
            .ok_or_else(|| invalid("missing delivery identity"))?;
        self.gap_count -= usize::from(gap_before != Overflow::default());
        let deliveries = self
            .items
            .drain(..count)
            .map(|item| {
                match &item.delivery.poll {
                    Poll::Record(Record::Value { .. }) => self.values -= 1,
                    Poll::Record(record) => {
                        self.controls -= 1;
                        self.evidence_bytes -= observation_size(record);
                    }
                    _ => {}
                }
                item.delivery
            })
            .collect();
        self.bytes -= bytes;
        let batch = Arc::new(NativeBatch {
            id,
            deliveries,
            payload_bytes: bytes,
            gap_before,
        });
        self.pending = Some(Arc::clone(&batch));
        Ok(Some(batch))
    }

    pub fn deadline(&self, until: Instant, limits: BatchLimits) -> Instant {
        self.items
            .front()
            .map_or(until, |front| until.min(front.arrived + limits.max_age))
    }

    pub fn acknowledge(&mut self, id: u64, progress: Progress) -> Result<(), DesktopError> {
        if self.last_ack == Some((id, progress)) {
            return Ok(());
        }
        let batch = self
            .pending
            .as_ref()
            .filter(|batch| batch.id == id)
            .ok_or_else(|| invalid("no matching retained native batch"))?;
        self.status.delivered += batch.deliveries.len() as u64;
        if progress == Progress::Durable {
            self.status.durable = self.status.delivered;
        }
        self.last_ack = Some((id, progress));
        self.pending = None;
        Ok(())
    }
}
