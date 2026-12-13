// crates/ubm-mobile/tests/native_consumer.rs
mod common;
use common::{self as test_common, Reply, Scripted};
use std::sync::Arc;
use ubm_mobile::{
    MobilePlatform, OrderedEnd, OrderedRecord, OrderedRegistration,
    OrderedSourceGeneration as SourceGeneration, RadioCompletion, RadioRequest,
};

use serde_json::{Value, json};
use std::sync::Mutex;

async fn request(session: &ubm_mobile::MobileSession, args: &Value) -> Value {
    let (send, recv) = tokio::sync::oneshot::channel();
    session.native_consumer(
        &args.to_string(),
        Box::new(move |value| send.send(value).unwrap()),
    );
    test_common::parse(&recv.await.unwrap())
}

async fn success(session: &ubm_mobile::MobileSession, args: &Value) -> Value {
    let reply = request(session, args).await;
    assert_eq!(reply["ok"], true, "{args} => {reply}");
    reply["value"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_disposal_cannot_consume_or_release_the_native_recording() {
    for platform in [MobilePlatform::Android, MobilePlatform::Apple] {
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            roundtrip(platform, false),
        )
        .await
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_failure_can_be_recovered_after_capacity_refusal() {
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        roundtrip(MobilePlatform::Apple, true),
    )
    .await
    .unwrap();
}

async fn roundtrip(platform: MobilePlatform, oversized: bool) {
    let queued = Arc::new(Mutex::new(Vec::<OrderedRecord>::new()));
    let source = queued.clone();
    let member = OrderedRegistration {
        member_id: 0,
        source_member: 11,
        epoch: 2,
    };
    let radio = Scripted::new(Box::new(move |request| match request {
        RadioRequest::Discover { .. } => Reply::Now(RadioCompletion::DiscoveredScoped {
            services: test_common::polar_services(),
            identity: ubm_desktop::boundary::GattSnapshotIdentity {
                owner: "graph".into(),
                attachment: 1,
                revision: 1,
            },
        }),
        RadioRequest::OrderedOpen { .. } => Reply::Now(RadioCompletion::OrderedOpened {
            generation: SourceGeneration::Counter(7),
            members: vec![member],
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
        RadioRequest::OrderedDrain { .. } => {
            let records = std::mem::take(&mut *source.lock().unwrap());
            Reply::Now(RadioCompletion::OrderedRecords {
                batch_id: (!records.is_empty()).then_some(1),
                records,
            })
        }
        _ => test_common::polar_responder(request),
    }));
    let (host, _) = test_common::open(&radio, platform).await;
    let session = host.open_session("native").unwrap();
    test_common::ok(
        &test_common::call(
            &session,
            "scan.start",
            r#"{"serviceUuids":[],"duplicatePolicy":"all","operationId":"scan"}"#,
        )
        .await,
    );
    host.ingest(ubm_mobile::RadioIngress::Advertisement(
        ubm_mobile::Advertisement {
            peer_id: test_common::POLAR.into(),
            service_uuids: vec!["180D".into()],
            ..ubm_mobile::Advertisement::default()
        },
    ));
    test_common::drain_until(&session, |records| {
        !test_common::of_type(records, "adv").is_empty()
    })
    .await;
    let connected = test_common::ok(&test_common::call(&session, "connection.connect", &serde_json::json!({"peerId":test_common::POLAR,"lease":"lease-1","operationId":"connect"}).to_string()).await);
    let discovered = test_common::ok(&test_common::call(&session, "gatt.discover", &serde_json::json!({"peerId":test_common::POLAR,"lease":"lease-1","operationId":"discover"}).to_string()).await);

    let bridge = host.open_session("bridge").unwrap();
    let action = |name: &str| json!({"version":1,"action":name,"key":"1"});
    // Deliberately exceed the JSON reply limit on one synthetic route.
    let paged = platform == MobilePlatform::Android;
    let size = if paged { 850_000 } else { 128 };
    let reserve = json!({"version":1,"action":"reserve","key":"1","maxItems":2,"maxBytes":size,"maxAgeMs":50,
      "declaration":{"kind":"ordered-recording","version":1,"peerId":test_common::POLAR,
        "connectionGeneration":connected["connectionGeneration"],"databaseGeneration":discovered["databaseGeneration"],
        "maxItems":8,"maxBytes":if oversized {128} else {size.max(4096)},"maxControls":8,
        "members":[{"memberId":"0","publicMemberId":"sensor","delivery":null,"preference":null,
            "selector":{"serviceUuid":"180D","serviceOccurrence":"0","characteristicUuid":"2A37","characteristicOccurrence":"0"}}]}});
    assert_eq!(
        request(&bridge, &reserve).await["error"]["code"],
        "ownership.denied"
    );
    let registered = success(&session, &reserve).await;
    assert_eq!(registered, success(&session, &reserve).await);
    let mut other = reserve.clone();
    other["maxBytes"] = json!(127);
    assert_eq!(request(&session, &other).await["ok"], false);
    assert_eq!(radio.count(ubm_mobile::RequestKind::OrderedOpen), 0);
    success(&session, &action("open")).await;
    success(&session, &action("open")).await;
    assert_eq!(radio.count(ubm_mobile::RequestKind::OrderedOpen), 1);
    assert_eq!(request(&bridge, &action("prepare")).await["ok"], false);
    test_common::ok(&test_common::call(&bridge, "session.dispose", "{}").await);
    let refused = test_common::ok(&test_common::call(&session, "session.dispose", "{}").await);
    assert_eq!(refused["state"], "release-failed", "{refused}");
    queued.lock().unwrap().extend([
        OrderedRecord::Value {
            member,
            ordinal: 12,
            receipt: Some(ubm_core::central::NotificationReceipt {
                received_at_utc_ms: 12345.25,
                received_at_monotonic_ms: 77.5,
                clock_id: "radio".into(),
            }),
            value: if paged {
                vec![0xa5; 800_000]
            } else {
                vec![0, 255, 62]
            },
            delivery: ubm_desktop::ObservedDelivery::Notification,
            provenance: ubm_mobile::OrderedProvenance::Notification,
        },
        if oversized {
            OrderedRecord::SourceFailed {
                uncertain_tail: true,
                failure: ubm_mobile::PlatformFailure::new(
                    ubm_mobile::FailureKind::PermissionDenied,
                    "x".repeat(256),
                ),
                native_domain: None,
                native_code: None,
                failure_member: Some(member),
                rejected: None,
            }
        } else {
            OrderedRecord::Terminal {
                reason: OrderedEnd::ConnectionLost,
                uncertain_tail: true,
                native_domain: None,
                native_code: None,
                failure_member: None,
                rejected: None,
            }
        },
    ]);
    host.ingest(ubm_mobile::RadioIngress::OrderedWake {
        generation: SourceGeneration::Counter(7),
        group_id: registered["collectionId"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    });
    let first = loop {
        let value = success(&session, &action("prepare")).await;
        if !value.is_null() {
            break value;
        }
    };
    let initial = first;
    let first = if paged {
        use ubm_desktop::continuation_outbox::decode_base64;
        let mut page = initial.clone();
        let mut assembled = Vec::new();
        loop {
            assert!(page.to_string().len() < 1 << 20);
            assert_eq!(page["offset"], assembled.len());
            assembled.extend(decode_base64(page["chunkB64"].as_str().unwrap(), 524288).unwrap());
            if page["totalBytes"] == assembled.len() {
                break;
            }
            let mut request_page = action("prepare");
            request_page["batchId"] = initial["batchId"].clone();
            request_page["offset"] = json!(assembled.len());
            page = success(&session, &request_page).await;
        }
        let batch = test_common::ok(std::str::from_utf8(&assembled).unwrap());
        assert_eq!(
            decode_base64(
                batch["deliveries"][0]["record"]["bytesB64"]
                    .as_str()
                    .unwrap(),
                800_000
            )
            .unwrap(),
            vec![0xa5; 800_000]
        );
        batch
    } else {
        assert_eq!(initial["deliveries"][0]["record"]["bytesB64"], "AP8+");
        initial.clone()
    };
    assert_eq!(first["deliveries"][0]["record"]["ordinal"], "12");
    assert_eq!(
        first["deliveries"][0]["record"]["receipt"],
        json!({"receivedAtUtcMs":12345.25,"receivedAtMonotonicMs":77.5,"clockId":"radio","origin":"native"})
    );
    let (sent, received) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    session.native_consumer(
        &action("prepare").to_string(),
        Box::new(move |value| {
            sent.send(value).unwrap();
            wait.recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        }),
    );
    assert_eq!(test_common::ok(&received.await.unwrap()), initial);
    assert_eq!(success(&session, &action("status")).await["durable"], "0");
    let ack = |batch: &Value| json!({"version":1,"action":"ack","key":"1","batchId":batch["batchId"],"progress":"durable"});
    success(&session, &ack(&first)).await;
    success(&session, &ack(&first)).await;
    assert_eq!(request(&session, &action("prepare")).await["ok"], false);
    if !oversized {
        assert_ne!(success(&session, &action("stop")).await, "released");
        assert_eq!(
            success(&session, &action("status")).await["released"],
            false
        );
        assert_eq!(request(&session, &action("forget")).await["ok"], false);
    }
    resume.send(()).unwrap();
    if oversized {
        loop {
            let check = request(&session, &action("prepare")).await;
            if check["error"]["operation"] == "gatt.ordered.ingress.record-too-large" {
                break;
            }
            assert!(check["value"].is_null(), "{check}");
            tokio::task::yield_now().await;
        }
        let grow = json!({"version":1,"key":"1","action":"increase-capacity","maxBytes":4096});
        assert_eq!(success(&session, &grow).await["previousMaxBytes"], 128);
    }
    let mut records = first["deliveries"].as_array().unwrap().clone();
    while success(&session, &action("stop")).await != "released" {
        let batch = success(&session, &action("prepare")).await;
        if !batch.is_null() {
            records.extend_from_slice(batch["deliveries"].as_array().unwrap());
            success(&session, &ack(&batch)).await;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["record"]["kind"], "terminal");
    if oversized {
        assert_eq!(
            records[1]["record"]["reason"]["error"]["detail"],
            format!("permission-denied: {}", "x".repeat(256))
        );
    } else {
        assert_eq!(records[1]["record"]["reason"]["kind"], "connection-lost");
    }
    let status = success(&session, &action("status")).await;
    assert_eq!(status["durable"], "2");
    assert_eq!(status["tailUncertain"], true);
    success(&session, &action("forget")).await;
    success(&session, &action("forget")).await;
    assert_eq!(request(&session, &reserve).await["ok"], false);
    let mut pending = reserve.clone();
    pending["key"] = json!("2");
    success(&session, &pending).await;
    host.ingest(ubm_mobile::RadioIngress::NotificationSourceFailed {
        instance: ubm_mobile::Instance {
            peer_id: test_common::POLAR.into(),
            service_uuid: "invalid".into(),
            service_occurrence: 0,
            characteristic_uuid: "2A37".into(),
            characteristic_occurrence: 0,
        },
        epoch: 1,
        failure: ubm_mobile::PlatformFailure::new(
            ubm_mobile::FailureKind::PermissionDenied,
            "synthetic",
        ),
    });
    let next = |name: &str| json!({"version":1,"key":"2","action":name});
    assert_eq!(request(&session, &next("open")).await["ok"], false);
    assert_eq!(success(&session, &next("stop")).await, "released");
    success(&session, &next("forget")).await;
    let closed = test_common::ok(&test_common::call(&session, "session.dispose", "{}").await);
    assert_eq!(closed["state"], "released", "{closed}");
}
