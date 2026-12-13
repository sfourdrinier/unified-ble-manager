// crates/ubm-desktop/src/central/native_consumer_tests.rs
mod native_consumer_tests {
    use super::{
        DesktopCentral, FakeRadio, FaultOp, OpControl, RadioEvent, hrm_selector, hrm_service,
        notification_epoch, open, ready_peer,
    };
    use crate::boundary::{OrderedSourceRecovery, RadioBoundary};
    use crate::central::{LifecycleKind, OrderedCleanupOutcome};
    use crate::native_consumer::{BatchLimits, NativeConsumer, Progress};
    use crate::ordered_recording::{OrderedRecordingDeclaration, OrderedRecordingMember};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::timeout;
    use ubm_core::contracts::BleErrorCode;
    use ubm_core::ordered_notifications::{EndReason, LossScope, LossUnit, Poll, Record};

    const PEER: &str = "consumer-peer";
    const DEADLINE: Duration = Duration::from_secs(5);
    type Consumer = NativeConsumer<FakeRadio>;

    async fn fixture() -> Arc<DesktopCentral<FakeRadio>> {
        let central = Arc::new(open().await);
        ready_peer(&central, PEER, vec![hrm_service()]).await;
        central
    }

    fn limits(items: usize, bytes: usize) -> BatchLimits {
        BatchLimits {
            max_items: items,
            max_bytes: bytes,
            max_age: Duration::from_millis(20),
        }
    }

    async fn reserve(
        central: &Arc<DesktopCentral<FakeRadio>>,
        batch: BatchLimits,
    ) -> Arc<Consumer> {
        let key = central.peer_key_for(PEER).await.unwrap();
        let (connection_generation, database_generation) = central
            .with_core(|core| {
                (
                    core.connection_generation(&key).unwrap(),
                    core.database_generation(&key).unwrap(),
                )
            })
            .await;
        let declaration = OrderedRecordingDeclaration {
            peer_id: PEER.into(),
            connection_generation,
            database_generation,
            members: vec![OrderedRecordingMember {
                member_id: 7,
                public_member_id: "hr".into(),
                selector: hrm_selector(0),
                delivery: None,
                preference: None,
            }],
            max_items: 8,
            max_bytes: 128,
            max_controls: 8,
        };
        NativeConsumer::reserve(Arc::clone(central), declaration, batch).unwrap()
    }

    async fn subscribe(
        central: &Arc<DesktopCentral<FakeRadio>>,
        batch: BatchLimits,
    ) -> Arc<Consumer> {
        let consumer = reserve(central, batch).await;
        consumer
            .open(OpControl::budget_ms(5000).with_connection_lease("lease-a".into()))
            .await
            .unwrap();
        consumer
    }

    fn emit(radio: &FakeRadio, epoch: u64, value: &[u8]) {
        radio
            .push_event(notification_epoch(PEER, 0, value.to_vec(), epoch))
            .unwrap();
    }

    async fn accepted(consumer: &Consumer, count: u64) {
        timeout(DEADLINE, async {
            while consumer.status().await.accepted < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("consumer pump stalled before receiving the injected prefix");
    }

    // A shared CCCD can keep the opener's exact physical receipt pinned even
    // after the opener's logical stream has ended and its terminal was ACKed.
    async fn drain_terminal(consumer: &Arc<Consumer>, expected: EndReason) -> Vec<Poll> {
        let mut records = Vec::new();
        timeout(DEADLINE, async {
            loop {
                let outcome = consumer.stop(OpControl::budget_ms(5000)).await.unwrap();
                assert_ne!(
                    outcome,
                    OrderedCleanupOutcome::Released,
                    "released before terminal ACK"
                );
                if let Some(batch) = consumer.prepare().await.unwrap() {
                    records.extend(batch.deliveries.iter().map(|item| item.poll.clone()));
                    consumer
                        .acknowledge(batch.id, Progress::Delivered)
                        .await
                        .unwrap();
                    if let Some(Poll::Terminal(terminal)) = records.last() {
                        assert_eq!(terminal.reason, expected);
                        records.pop();
                        assert!(!records.iter().any(|p| matches!(p, Poll::Terminal(_))));
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("consumer failed to deliver the admitted prefix and terminal");
        records
    }

    async fn release(consumer: &Arc<Consumer>) {
        timeout(DEADLINE, async {
            while consumer.stop(OpControl::budget_ms(5000)).await.unwrap()
                != OrderedCleanupOutcome::Released
            {
                assert!(
                    consumer.prepare().await.unwrap().is_none(),
                    "data after terminal"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("consumer failed to release its physical receipt");
        // A lost stop response must be recoverable even after the group is retired.
        assert_eq!(
            consumer.stop(OpControl::unbounded()).await.unwrap(),
            OrderedCleanupOutcome::Released
        );
        assert!(consumer.prepare().await.unwrap().is_none());
    }

    async fn finish(consumer: &Arc<Consumer>, expected: EndReason) -> Vec<Poll> {
        let records = drain_terminal(consumer, expected).await;
        release(consumer).await;
        records
    }

    #[tokio::test]
    async fn a_consumer_without_a_connection_lease_cannot_borrow_another_owners_link() {
        let central = fixture().await;
        let consumer = reserve(&central, limits(1, 128)).await;
        let error = consumer.open(OpControl::unbounded()).await.unwrap_err();
        assert_eq!(error.code(), BleErrorCode::OwnershipDenied);
        let radio = central.boundary();
        assert!(!radio.calls().iter().any(|call| call == "ordered_open"));
        assert!(radio.enable_epochs().is_empty());
        release(&consumer).await;
        assert!(
            central
                .release_connection_lease(PEER, "lease-a", OpControl::budget_ms(5000))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn replacing_a_lease_under_the_same_name_does_not_reauthorize_a_stale_open() {
        let central = fixture().await;
        // The original fixture lease keeps the same connection and database live.
        let lease = "reusable";
        let control = || OpControl::budget_ms(5000).with_connection_lease(lease.into());
        let (first, stale) = central
            .connect_with_admission(PEER, lease, OpControl::budget_ms(5000))
            .await
            .unwrap();
        let previous = reserve(&central, limits(1, 128)).await;
        assert!(
            !central
                .release_connection_lease(PEER, lease, OpControl::budget_ms(5000))
                .await
                .unwrap()
        );
        let (second, current) = central
            .connect_with_admission(PEER, lease, OpControl::budget_ms(5000))
            .await
            .unwrap();
        assert_eq!(first.connection_generation, second.connection_generation);
        assert_ne!(stale, current);

        let failure = previous.open_admitted(control(), stale).await.unwrap_err();
        assert_eq!(failure.code(), BleErrorCode::OwnershipDenied);
        assert!(central.boundary().enable_epochs().is_empty());
        release(&previous).await;

        let replacement = reserve(&central, limits(1, 128)).await;
        replacement.open_admitted(control(), current).await.unwrap();
        let radio = central.boundary();
        emit(radio, radio.enable_epochs()[0].1, &[42]);
        let records = finish(&replacement, EndReason::Closed).await;
        assert!(
            matches!(records.as_slice(), [Poll::Record(Record::Value {value, ..})] if value == &[42])
        );
    }

    #[tokio::test]
    async fn timed_out_open_recovers_the_native_generation_and_settles_once() {
        let central = fixture().await;
        let radio = central.boundary();
        let consumer = reserve(&central, limits(1, 128)).await;
        // The radio creates the group but withholds the receipt until the caller
        // times out. Only a subsequent recovery can identify that source.
        radio.block_op(FaultOp::OrderedOpen);
        let result = timeout(
            DEADLINE,
            consumer.open(OpControl::budget_ms(250).with_connection_lease("lease-a".into())),
        )
        .await
        .unwrap();
        radio.unblock_op(FaultOp::OrderedOpen);
        let error = result.unwrap_err();
        assert_eq!(error.code(), BleErrorCode::OperationTimedOut);
        assert_eq!(error.operation(), "gatt.ordered.source");
        let OrderedSourceRecovery::Ready(source) = radio
            .recover_ordered_source(PEER, consumer.collection_id())
            .await
            .unwrap()
        else {
            panic!("the radio must hold an installed group despite the timeout");
        };
        assert!(radio.enable_epochs().is_empty());
        let setup_failure = EndReason::SetupFailed(
            crate::ordered_notification_groups::failure_from_desktop(&error),
        );
        assert!(finish(&consumer, setup_failure).await.is_empty());
        let status = consumer.status().await;
        assert_eq!(status.source_generation, Some(source.source_generation));
        assert_eq!(
            radio
                .calls()
                .iter()
                .filter(|call| *call == "ordered_open")
                .count(),
            1
        );
        assert!(matches!(
            radio
                .recover_ordered_source(PEER, consumer.collection_id())
                .await
                .unwrap(),
            OrderedSourceRecovery::NotStarted
        ));
    }

    #[tokio::test]
    async fn stalled_consumer_cannot_block_its_peer_or_disable_the_shared_cccd() {
        let central = fixture().await;
        let slow = subscribe(&central, limits(1, 128)).await;
        let fast = subscribe(&central, limits(1, 128)).await;
        let radio = central.boundary();
        let registrations = radio.enable_epochs();
        assert_eq!(registrations.len(), 1);
        let epoch = registrations[0].1;
        assert_ne!(slow.collection_id(), fast.collection_id());
        assert!(
            central
                .poll_ordered_delivery(PEER, slow.collection_id())
                .await
                .is_err()
        );

        // The session that issued the original connect leaves. Both native owners
        // still have independent claims and must keep receiving this registration.
        assert!(
            !central
                .release_connection_lease(PEER, "lease-a", OpControl::budget_ms(5000))
                .await
                .unwrap()
        );

        let mut retained = None;
        for n in 0..32u8 {
            emit(radio, epoch, &[n, 0xff]);
            accepted(&fast, u64::from(n) + 1).await;
            let batch = fast.prepare().await.unwrap().unwrap();
            assert_eq!(batch.deliveries.len(), 1);
            assert!(matches!(
                &batch.deliveries[0].poll,
                Poll::Record(Record::Value { member: 7, ordinal, value, .. })
                    if ordinal == &u64::from(n) && value == &[n, 0xff]
            ));
            fast.acknowledge(batch.id, Progress::Durable).await.unwrap();
            if n == 0 {
                accepted(&slow, 1).await;
                retained = slow.prepare().await.unwrap();
            }
        }
        let retained = retained.unwrap();
        assert_eq!(fast.status().await.durable, 32);
        assert_eq!(slow.status().await.delivered, 0);
        assert_eq!(
            slow.prepare().await.unwrap().unwrap().deliveries,
            retained.deliveries
        );
        slow.acknowledge(retained.id, Progress::Delivered)
            .await
            .unwrap();
        let residual = drain_terminal(&slow, EndReason::Closed).await;
        assert_eq!(
            slow.stop(OpControl::budget_ms(5000)).await.unwrap(),
            OrderedCleanupOutcome::PendingSource
        );
        let delivered = residual
            .iter()
            .filter(|item| matches!(item, Poll::Record(Record::Value { .. })))
            .count() as u64
            + 1;
        let status = slow.status().await;
        assert!(status.dropped_values > 0);
        assert_eq!(delivered + status.dropped_values, 32);
        assert_eq!(status.dropped_bytes, 2 * status.dropped_values);
        assert_eq!(status.durable, 0);
        assert!(radio.disable_epochs().is_empty());
        emit(radio, epoch, &[42]);
        accepted(&fast, 33).await;
        assert!(slow.prepare().await.unwrap().is_none());
        assert!(
            slow.acknowledge(retained.id, Progress::Durable)
                .await
                .is_err()
        );
        assert_eq!(slow.status().await, status);
        let residual = finish(&fast, EndReason::Closed).await;
        release(&slow).await;
        assert!(
            matches!(residual.as_slice(), [Poll::Record(Record::Value { value, .. })] if value == &[42])
        );
        assert_eq!(radio.disable_epochs(), registrations);
        assert_eq!(
            radio
                .calls()
                .iter()
                .filter(|call| *call == "disconnect")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_joiner_can_release_while_the_original_registration_stays_live() {
        let central = fixture().await;
        let opener = subscribe(&central, limits(1, 128)).await;
        let joiner = subscribe(&central, limits(1, 128)).await;
        let radio = central.boundary();
        let registrations = radio.enable_epochs();
        assert_eq!(registrations.len(), 1);
        assert!(finish(&joiner, EndReason::Closed).await.is_empty());
        assert!(radio.disable_epochs().is_empty());
        emit(radio, registrations[0].1, &[8]);
        let last = finish(&opener, EndReason::Closed).await;
        assert!(
            matches!(last.as_slice(), [Poll::Record(Record::Value {value, ..})] if value == &[8])
        );
        assert_eq!(radio.disable_epochs(), registrations);
    }

    #[tokio::test]
    async fn byte_split_keeps_the_next_value_and_original_source_loss_after_a_lost_ack() {
        let central = fixture().await;
        let consumer = subscribe(&central, limits(4, 5)).await;
        let radio = central.boundary();
        let epoch = radio.enable_epochs()[0].1;
        emit(radio, epoch, &[1, 2, 3]);
        radio.stage_ordered_source_loss(PEER, Some(5)).unwrap();
        emit(radio, epoch, &[4, 5, 6]);
        accepted(&consumer, 3).await;
        let first = consumer.prepare().await.unwrap().unwrap();
        assert_eq!(first.payload_bytes, 3);
        assert_eq!(first.deliveries.len(), 2);
        assert!(matches!(&first.deliveries[0].poll,
            Poll::Record(Record::Value { value, .. }) if value == &[1, 2, 3]));
        assert!(matches!(
            &first.deliveries[1].poll,
            Poll::Record(Record::Loss {
                scope: LossScope::Unknown,
                unit: LossUnit::SourceRecords,
                count: Some(5),
                bytes: None
            })
        ));
        assert!(
            consumer
                .acknowledge(first.id + 1, Progress::Durable)
                .await
                .is_err()
        );
        assert_eq!(
            consumer.prepare().await.unwrap().unwrap().deliveries,
            first.deliveries
        );
        consumer
            .acknowledge(first.id, Progress::Delivered)
            .await
            .unwrap();
        assert_eq!(consumer.status().await.durable, 0);
        let second = timeout(DEADLINE, consumer.prepare())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(second.deliveries.len(), 1);
        assert!(matches!(&second.deliveries[0].poll,
            Poll::Record(Record::Value { value, .. }) if value == &[4, 5, 6]));
        consumer
            .acknowledge(first.id, Progress::Delivered)
            .await
            .unwrap();
        assert_eq!(consumer.prepare().await.unwrap().unwrap().id, second.id);
        consumer
            .acknowledge(second.id, Progress::Durable)
            .await
            .unwrap();
        let status = consumer.status().await;
        assert_eq!(
            (status.delivered, status.durable, status.dropped_values),
            (3, 3, 0)
        );
        assert!(finish(&consumer, EndReason::Closed).await.is_empty());
    }

    #[tokio::test]
    async fn an_oversized_value_is_counted_before_the_next_item_even_when_the_delivery_is_retried()
    {
        let central = fixture().await;
        let consumer = subscribe(&central, limits(3, 4)).await;
        let radio = central.boundary();
        let epoch = radio.enable_epochs()[0].1;
        emit(radio, epoch, &[1]);
        emit(radio, epoch, &[2, 3, 4, 5, 6]);
        emit(radio, epoch, &[7, 8, 9]);
        accepted(&consumer, 2).await;
        let before = consumer.prepare().await.unwrap().unwrap();
        assert_eq!(before.deliveries.len(), 1);
        assert_eq!(before.gap_before.values, 0);
        consumer
            .acknowledge(before.id, Progress::Delivered)
            .await
            .unwrap();

        let after = consumer.prepare().await.unwrap().unwrap();
        assert_eq!(after.deliveries.len(), 1);
        assert_eq!((after.gap_before.values, after.gap_before.bytes), (1, 5));
        assert!(matches!(&after.deliveries[0].poll,
            Poll::Record(Record::Value { ordinal: 2, value, .. }) if value == &[7, 8, 9]));
        assert_eq!(
            consumer.prepare().await.unwrap().unwrap().gap_before,
            after.gap_before
        );
        consumer
            .acknowledge(after.id, Progress::Delivered)
            .await
            .unwrap();
        assert!(finish(&consumer, EndReason::Closed).await.is_empty());
        assert_eq!(consumer.status().await.dropped_values, 1);
    }

    #[tokio::test]
    async fn cancelled_prepare_and_failed_fence_preserve_the_prefix_for_retry() {
        let central = fixture().await;
        let consumer = subscribe(
            &central,
            BatchLimits {
                max_age: Duration::from_secs(1),
                ..limits(4, 128)
            },
        )
        .await;
        let radio = central.boundary();
        emit(radio, radio.enable_epochs()[0].1, &[23]);
        accepted(&consumer, 1).await;
        tokio::select! {
            biased;
            _ = consumer.prepare() => panic!("partial batch returned before its age limit"),
            () = std::future::ready(()) => {}
        }
        radio.fail_next(FaultOp::OrderedSourceFence, "injected fence failure");
        let error = consumer.stop(OpControl::budget_ms(5000)).await.unwrap_err();
        assert_eq!(error.detail(), Some("injected fence failure"));
        let residual = finish(&consumer, EndReason::Closed).await;
        assert!(
            matches!(residual.as_slice(), [Poll::Record(Record::Value { value, .. })] if value == &[23])
        );
    }

    #[tokio::test]
    async fn a_late_stop_after_reconnect_releases_only_the_original_generation() {
        let central = fixture().await;
        let radio = central.boundary();
        let mut events = central.lifecycle_events();
        let old = subscribe(&central, limits(1, 128)).await;
        let old_epoch = radio.enable_epochs()[0].1;
        emit(radio, old_epoch, &[1]);
        radio.push_event(RadioEvent::Lost(PEER.into())).unwrap();
        let event = timeout(DEADLINE, events.recv()).await.unwrap().unwrap();
        assert_eq!(event.kind, LifecycleKind::LinkLost);

        central
            .connect(PEER, "lease-a", OpControl::budget_ms(5000))
            .await
            .unwrap();
        radio
            .push_event(RadioEvent::Connected(PEER.into()))
            .unwrap();
        central
            .discover(PEER, "lease-a", OpControl::budget_ms(5000))
            .await
            .unwrap();
        let new = subscribe(&central, limits(1, 128)).await;
        assert_ne!(
            old.status().await.source_generation,
            new.status().await.source_generation
        );
        let epoch = radio.enable_epochs().last().unwrap().1;
        assert_ne!(epoch, old_epoch);
        let prefix = finish(&old, EndReason::ConnectionLost).await;
        assert!(
            matches!(prefix.as_slice(), [Poll::Record(Record::Value {value, ..})] if value == &[1])
        );
        emit(radio, old_epoch, &[2]);
        emit(radio, epoch, &[3]);
        let records = finish(&new, EndReason::Closed).await;
        assert!(
            matches!(records.as_slice(), [Poll::Record(Record::Value {value, ..})] if value == &[3])
        );
        assert!(!radio.calls().iter().any(|call| call == "disconnect"));
    }

    #[tokio::test]
    async fn service_invalidation_fences_the_old_member_before_rediscovery() {
        let central = fixture().await;
        let mut events = central.lifecycle_events();
        let old = subscribe(&central, limits(1, 128)).await;
        let radio = central.boundary();
        let old_epoch = radio.enable_epochs()[0].1;
        emit(radio, old_epoch, &[11]);
        radio
            .push_event(RadioEvent::ServicesChanged(PEER.into()))
            .unwrap();
        let event = timeout(DEADLINE, events.recv()).await.unwrap().unwrap();
        assert_eq!(event.kind, LifecycleKind::ServicesChanged);
        let prefix = finish(&old, EndReason::ServiceChanged).await;
        assert!(
            matches!(prefix.as_slice(), [Poll::Record(Record::Value { value, .. })] if value == &[11])
        );
        central
            .discover(PEER, "lease-a", OpControl::budget_ms(5000))
            .await
            .unwrap();
        let fresh = subscribe(&central, limits(1, 128)).await;
        let epoch = radio.enable_epochs().last().unwrap().1;
        assert_ne!(old_epoch, epoch);
        emit(radio, old_epoch, &[12]);
        emit(radio, epoch, &[13]);
        let records = finish(&fresh, EndReason::Closed).await;
        assert!(
            matches!(records.as_slice(), [Poll::Record(Record::Value { value, .. })] if value == &[13])
        );
    }
}
