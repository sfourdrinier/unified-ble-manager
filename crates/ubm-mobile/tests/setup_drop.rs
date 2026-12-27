// crates/ubm-mobile/tests/setup_drop.rs
//! A peer that leaves while its recording subscribes must be connectable again.
mod common;
use common::{self as test_common, Reply, Scripted};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use ubm_mobile::{
    FailureKind, MobilePlatform, MobileSession, OrderedEnableStatus, OrderedEnd, OrderedRecord,
    OrderedRegistration, OrderedSourceGeneration, PlatformFailure, RadioCompletion, RadioIngress,
    RadioRequest, RequestKind,
};

const PEER: &str = test_common::POLAR;
/// Heart rate, its control and data, battery level and battery status.
const MEMBERS: usize = 5;

async fn consumer(session: &MobileSession, args: Value) -> Value {
    let (send, recv) = tokio::sync::oneshot::channel();
    session.native_consumer(
        &args.to_string(),
        Box::new(move |value| send.send(value).unwrap()),
    );
    test_common::parse(&recv.await.unwrap())
}

fn action(name: &str) -> Value {
    json!({"version":1,"action":name,"key":"1"})
}

async fn raw(session: &MobileSession, op: &str, args: Value) -> Value {
    test_common::parse(&test_common::call(session, op, &args.to_string()).await)
}

fn gone(dispatched: bool) -> RadioCompletion {
    let detail = "the connection ended";
    RadioCompletion::Failed(if dispatched {
        PlatformFailure::new(FailureKind::Platform, detail)
    } else {
        PlatformFailure::not_dispatched(FailureKind::PathStale, detail)
    })
}

/// The queue rules of `OwnedOrderedNotificationIngress`: one end, a barrier only before it, and
/// every record stays until its batch is acknowledged.
#[derive(Default)]
struct Source {
    group: u64,
    records: Vec<OrderedRecord>,
    ended: bool,
    batch: Option<(u64, Vec<OrderedRecord>)>,
}

impl Source {
    fn end(&mut self, reason: OrderedEnd) {
        if !std::mem::replace(&mut self.ended, true) {
            self.records.push(OrderedRecord::Terminal {
                reason,
                uncertain_tail: true,
                native_domain: None,
                native_code: None,
                failure_member: None,
                rejected: None,
            });
        }
    }
}

/// `held` is the member whose subscription is outstanding when the link ends.
async fn drop_while_subscribing(platform: MobilePlatform, held: usize, failure_first: bool) {
    let lost = Arc::new(AtomicBool::new(false));
    let gone_now = lost.clone();
    let source = Arc::new(Mutex::new(Source::default()));
    let fifo = source.clone();
    let mut enables = 0usize;
    let radio = Scripted::new(Box::new(move |request| {
        let ended = gone_now.load(Ordering::SeqCst);
        match request {
            RadioRequest::Connect { .. } => {
                gone_now.store(false, Ordering::SeqCst);
                Reply::Now(RadioCompletion::Unit)
            }
            RadioRequest::Discover { .. } => Reply::Now(RadioCompletion::DiscoveredScoped {
                services: {
                    let mut services = test_common::polar_services();
                    let base = services[0].characteristics[0].clone();
                    services[0].characteristics = (0..MEMBERS as u64)
                        .map(|occurrence| {
                            let mut next = base.clone();
                            next.occurrence = occurrence;
                            next
                        })
                        .collect();
                    services
                },
                identity: ubm_desktop::boundary::GattSnapshotIdentity {
                    owner: "graph".into(),
                    attachment: 1,
                    revision: 1,
                },
            }),
            RadioRequest::OrderedOpen { group_id, .. } => {
                *fifo.lock().unwrap() = Source {
                    group: *group_id,
                    ..Source::default()
                };
                Reply::Now(RadioCompletion::OrderedOpened {
                    generation: OrderedSourceGeneration::Counter(*group_id),
                    members: (0..MEMBERS as u64)
                        .map(|member_id| OrderedRegistration {
                            member_id,
                            source_member: 11 + member_id,
                            epoch: 2,
                        })
                        .collect(),
                })
            }
            RadioRequest::OrderedRetainClaim {
                generation, member, ..
            } => Reply::Now(RadioCompletion::OrderedClaim {
                generation: generation.clone(),
                member: *member,
            }),
            RadioRequest::OrderedEnableNotifications { .. } => {
                enables += 1;
                if enables == held + 1 {
                    Reply::Hold
                } else if ended {
                    Reply::Now(gone(false))
                } else {
                    Reply::Now(RadioCompletion::NotifyEnabled(
                        ubm_desktop::ObservedDelivery::Notification,
                    ))
                }
            }
            // A disconnect releases every subscription of its link in the same queue turn.
            RadioRequest::OrderedEnableSettlement { .. } => {
                Reply::Now(RadioCompletion::OrderedEnableStatus(if ended {
                    OrderedEnableStatus::Released(None)
                } else {
                    OrderedEnableStatus::Enabled(ubm_desktop::ObservedDelivery::Notification)
                }))
            }
            RadioRequest::OrderedClose { .. } => {
                fifo.lock().unwrap().end(OrderedEnd::Closed);
                Reply::Now(RadioCompletion::Unit)
            }
            RadioRequest::OrderedBarrier { barrier_id, .. } => {
                let mut source = fifo.lock().unwrap();
                if source.ended {
                    return Reply::Now(RadioCompletion::Failed(PlatformFailure::not_dispatched(
                        FailureKind::Platform,
                        "ordered source refused the operation",
                    )));
                }
                source.records.push(OrderedRecord::Barrier {
                    barrier_id: *barrier_id,
                    uncertain_tail: true,
                });
                Reply::Now(RadioCompletion::Unit)
            }
            RadioRequest::OrderedDrain { id, .. } => {
                let mut source = fifo.lock().unwrap();
                if source.batch.is_none() && !source.records.is_empty() {
                    let records = std::mem::take(&mut source.records);
                    source.batch = Some((*id, records));
                }
                let batch = source.batch.clone();
                Reply::Now(RadioCompletion::OrderedRecords {
                    batch_id: batch.as_ref().map(|(id, _)| *id),
                    records: batch.map_or_else(Vec::new, |(_, records)| records),
                })
            }
            RadioRequest::OrderedAcknowledgeBatch { .. } => {
                fifo.lock().unwrap().batch = None;
                Reply::Now(RadioCompletion::Unit)
            }
            // No platform disables what was never enabled on a link that is gone.
            RadioRequest::DisableNotifications { .. } => Reply::Now(gone(false)),
            _ => test_common::polar_responder(request),
        }
    }));
    let (host, _) = test_common::open(&radio, platform).await;
    let session = host.open_session("native").unwrap();
    host.ingest(RadioIngress::Advertisement(ubm_mobile::Advertisement {
        peer_id: PEER.into(),
        ..Default::default()
    }));
    let connected = raw(
        &session,
        "connection.connect",
        json!({"peerId":PEER,"lease":"hub-1","operationId":"c1","intent":"when-available"}),
    )
    .await;
    assert_eq!(connected["ok"], true, "{connected}");
    let discovered = raw(
        &session,
        "gatt.discover",
        json!({"peerId":PEER,"lease":"hub-1","operationId":"d1"}),
    )
    .await;
    let members: Vec<_> = (0..MEMBERS)
        .map(|n| json!({"memberId":n.to_string(),"publicMemberId":format!("m{n}"),"delivery":null,"preference":null,
            "selector":{"serviceUuid":"180D","serviceOccurrence":"0","characteristicUuid":"2A37","characteristicOccurrence":n.to_string()}}))
        .collect();
    let reserved = consumer(
        &session,
        json!({"version":1,"action":"reserve","key":"1","maxItems":8,"maxBytes":4096,"maxAgeMs":50,
        "declaration":{"kind":"ordered-recording","version":1,"peerId":PEER,
            "connectionGeneration":connected["value"]["connectionGeneration"],
            "databaseGeneration":discovered["value"]["databaseGeneration"],
            "maxItems":64,"maxBytes":65536,"maxControls":16,"members":members}}),
    )
    .await;
    assert_eq!(reserved["ok"], true, "{reserved}");
    let opening = consumer(
        &session,
        json!({"version":1,"action":"open","key":"1","budgetMs":10000}),
    );
    let dropping = async {
        let since = std::time::Instant::now();
        let id = loop {
            assert!(
                since.elapsed() < Duration::from_secs(8),
                "never subscribed: {:?}",
                radio.kinds()
            );
            if let Some(id) = radio
                .held_of(RequestKind::OrderedEnableNotifications)
                .first()
            {
                break *id;
            }
            tokio::task::yield_now().await;
        };
        lost.store(true, Ordering::SeqCst);
        let link = RadioIngress::ConnectionScoped {
            peer_id: PEER.into(),
            expected_generation: connected["value"]["connectionGeneration"]
                .as_str()
                .unwrap()
                .into(),
            connected: false,
            status: Some(6),
        };
        let wake = {
            let mut source = source.lock().unwrap();
            source.end(OrderedEnd::ConnectionLost);
            RadioIngress::OrderedWake {
                generation: OrderedSourceGeneration::Counter(source.group),
                group_id: source.group,
            }
        };
        host.ingest(wake);
        if failure_first {
            radio.answer(id, gone(true));
            host.ingest(link);
        } else {
            host.ingest(link);
            radio.answer(id, gone(true));
        }
    };
    let (opened, ()) = tokio::join!(opening, dropping);
    assert_eq!(opened["ok"], false, "{opened}");
    // What a recorder does: stop, read and acknowledge what is left, and only then let go.
    let mut stopped = Value::Null;
    for _ in 0..100 {
        stopped = consumer(&session, action("stop")).await;
        if stopped["value"] == "released" {
            break;
        }
        let batch = consumer(&session, action("prepare")).await;
        if let Some(id) = batch["value"]["batchId"].as_str() {
            let ack =
                json!({"version":1,"action":"ack","key":"1","batchId":id,"progress":"delivered"});
            consumer(&session, ack).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let case = format!("{platform:?}, lost on {held}, failure first {failure_first}");
    assert_eq!(stopped["value"], "released", "{case}: {stopped}");
    let forgot = consumer(&session, action("forget")).await;
    assert_eq!(forgot["ok"], true, "{case}: {forgot}");
    let released = raw(
        &session,
        "connection.disconnect",
        json!({"peerId":PEER,"lease":"hub-1"}),
    )
    .await;
    assert_eq!(released["value"]["state"], "released", "{case}: {released}");
    let again = raw(
        &session,
        "connection.connect",
        json!({"peerId":PEER,"lease":"hub-2","operationId":"c2","intent":"when-available"}),
    )
    .await;
    assert_eq!(again["ok"], true, "{case}: {again}");
    assert_eq!(radio.count(RequestKind::Connect), 2, "{case}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_lost_while_subscribing_can_connect_again() {
    for platform in [MobilePlatform::Apple, MobilePlatform::Android] {
        for held in 0..MEMBERS {
            for failure_first in [true, false] {
                drop_while_subscribing(platform, held, failure_first).await;
            }
        }
    }
}
