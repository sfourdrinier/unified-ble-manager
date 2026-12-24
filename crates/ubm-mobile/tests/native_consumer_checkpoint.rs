// crates/ubm-mobile/tests/native_consumer_checkpoint.rs
//! Closing one channel asks the platform for a checkpoint in every stream of the peer. The
//! streams that keep running lost nothing, so their owner must read values and no loss.
mod common;
use common::{self as test_common, Reply, Scripted};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use ubm_mobile::{
    MobilePlatform, MobileSession, OrderedRecord, OrderedRegistration, OrderedSourceGeneration,
    RadioCompletion, RadioIngress, RadioRequest, RequestKind,
};

const FILES: &str = "FB005C51-02E7-F387-1CAD-8ACD2D8DF0C8";
const HEART: OrderedRegistration = OrderedRegistration {
    member_id: 0,
    source_member: 11,
    epoch: 2,
};

fn heart(ordinal: u64) -> OrderedRecord {
    OrderedRecord::Value {
        member: HEART,
        ordinal,
        receipt: None,
        value: vec![u8::try_from(ordinal).unwrap()],
        delivery: ubm_desktop::ObservedDelivery::Notification,
        provenance: ubm_mobile::OrderedProvenance::Notification,
    }
}

/// A radio whose live stream holds one value on each side of every checkpoint, marked the way
/// CoreBluetooth and Android's GATT owner both mark it.
fn radio(queue: Arc<Mutex<Vec<OrderedRecord>>>, ordinal: Arc<AtomicU64>) -> Arc<Scripted> {
    Scripted::new(Box::new(move |request| match request {
        RadioRequest::Discover { .. } => {
            let mut services = test_common::polar_services();
            let mut files = services[0].characteristics[0].clone();
            files.uuid = FILES.into();
            services[0].characteristics.push(files);
            Reply::Now(RadioCompletion::DiscoveredScoped {
                services,
                identity: ubm_desktop::boundary::GattSnapshotIdentity {
                    owner: "graph".into(),
                    attachment: 1,
                    revision: 1,
                },
            })
        }
        RadioRequest::OrderedOpen { group_id, .. } => Reply::Now(RadioCompletion::OrderedOpened {
            generation: OrderedSourceGeneration::Counter(*group_id),
            members: vec![HEART],
        }),
        RadioRequest::OrderedRetainClaim {
            generation, member, ..
        } => Reply::Now(RadioCompletion::OrderedClaim {
            generation: generation.clone(),
            member: *member,
        }),
        RadioRequest::OrderedEnableNotifications { .. } => Reply::Now(
            RadioCompletion::NotifyEnabled(ubm_desktop::ObservedDelivery::Notification),
        ),
        RadioRequest::OrderedEnableSettlement { .. } => Reply::Now(
            RadioCompletion::OrderedEnableStatus(ubm_mobile::OrderedEnableStatus::Enabled(
                ubm_desktop::ObservedDelivery::Notification,
            )),
        ),
        RadioRequest::OrderedBarrier { barrier_id, .. } => {
            queue.lock().unwrap().extend([
                heart(ordinal.fetch_add(1, Ordering::SeqCst)),
                OrderedRecord::Barrier {
                    barrier_id: *barrier_id,
                    uncertain_tail: true,
                },
                heart(ordinal.fetch_add(1, Ordering::SeqCst)),
            ]);
            Reply::Now(RadioCompletion::Unit)
        }
        RadioRequest::OrderedDrain { id, .. } => {
            let records = std::mem::take(&mut *queue.lock().unwrap());
            Reply::Now(RadioCompletion::OrderedRecords {
                batch_id: (!records.is_empty()).then_some(*id),
                records,
            })
        }
        _ => test_common::polar_responder(request),
    }))
}

async fn native(session: &MobileSession, action: &str, extra: Value) -> Value {
    let mut args = json!({"version":1,"action":action,"key":"1"});
    for (name, value) in extra.as_object().unwrap() {
        args[name] = value.clone();
    }
    loop {
        let (send, reply) = tokio::sync::oneshot::channel();
        session.native_consumer(
            &args.to_string(),
            Box::new(move |value| send.send(value).unwrap()),
        );
        let reply = test_common::parse(&reply.await.unwrap());
        if reply["ok"] == true {
            return reply["value"].clone();
        }
        assert_eq!(reply["error"]["code"], "lifecycle.invalid-state", "{reply}");
        tokio::task::yield_now().await;
    }
}

async fn invoke(session: &MobileSession, op: &str, args: Value) -> Value {
    test_common::ok(&test_common::call(session, op, &args.to_string()).await)
}

async fn checkpoints(platform: MobilePlatform) {
    const TRANSFERS: u64 = 3;
    let peer = test_common::POLAR;
    let radio = radio(Arc::default(), Arc::new(AtomicU64::new(1)));
    let (host, _) = test_common::open(&radio, platform).await;
    let session = host.open_session("native").unwrap();
    invoke(
        &session,
        "scan.start",
        json!({"serviceUuids":[],"duplicatePolicy":"all","operationId":"scan"}),
    )
    .await;
    host.ingest(RadioIngress::Advertisement(ubm_mobile::Advertisement {
        peer_id: peer.into(),
        service_uuids: vec!["180D".into()],
        ..ubm_mobile::Advertisement::default()
    }));
    test_common::drain_until(&session, |records| {
        !test_common::of_type(records, "adv").is_empty()
    })
    .await;
    let link = |op: &str| json!({"peerId":peer,"lease":"lease","operationId":op});
    let connected = invoke(&session, "connection.connect", link("connect")).await;
    let discovered = invoke(&session, "gatt.discover", link("discover")).await;
    native(&session, "reserve", json!({"maxItems":16,"maxBytes":4096,"maxAgeMs":50,
        "declaration":{"kind":"ordered-recording","version":1,"peerId":peer,
          "connectionGeneration":connected["connectionGeneration"],"databaseGeneration":discovered["databaseGeneration"],
          "maxItems":16,"maxBytes":4096,"maxControls":8,
          "members":[{"memberId":"0","publicMemberId":"heart","delivery":null,"preference":null,
            "selector":{"serviceUuid":"180D","serviceOccurrence":"0","characteristicUuid":"2A37","characteristicOccurrence":"0"}}]}})).await;
    native(&session, "open", json!({})).await;

    let mut files = test_common::selector();
    files["characteristicUuid"] = json!(FILES);
    for transfer in 0..TRANSFERS {
        invoke(
            &session,
            "gatt.subscribe",
            json!({"peerId":peer,"selector":files,"consumer":"files",
            "deliveryMode":"require-notification","operationId":format!("open-{transfer}")}),
        )
        .await;
        invoke(
            &session,
            "gatt.unsubscribe",
            json!({"peerId":peer,"selector":files,"consumer":"files",
            "operationId":format!("close-{transfer}")}),
        )
        .await;
    }
    assert_eq!(
        radio.count(RequestKind::OrderedBarrier),
        usize::try_from(TRANSFERS).unwrap()
    );

    let mut ordinals = Vec::new();
    let mut losses = Vec::new();
    while ordinals.len() < usize::try_from(TRANSFERS * 2).unwrap() {
        let batch = native(&session, "prepare", json!({})).await;
        if batch.is_null() {
            tokio::task::yield_now().await;
            continue;
        }
        for item in batch["deliveries"].as_array().unwrap() {
            match item["record"]["kind"].as_str().unwrap() {
                "value" => ordinals.push(item["record"]["ordinal"].as_str().unwrap().to_owned()),
                _ => losses.push(item["record"].clone()),
            }
        }
        native(
            &session,
            "ack",
            json!({"batchId":batch["batchId"],"progress":"delivered"}),
        )
        .await;
    }
    assert_eq!(ordinals, ["1", "2", "3", "4", "5", "6"]);
    assert_eq!(losses, Vec::<Value>::new(), "{platform:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_another_channel_reports_no_loss_in_a_stream_that_keeps_running() {
    for platform in [MobilePlatform::Apple, MobilePlatform::Android] {
        tokio::time::timeout(Duration::from_secs(8), checkpoints(platform))
            .await
            .unwrap();
    }
}
