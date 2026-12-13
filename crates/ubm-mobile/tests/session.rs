// crates/ubm-mobile/tests/session.rs
//! Mobile owner behaviour over the scripted platform radio.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use serde_json::{Value, json};
use ubm_desktop::continuation_journal::JournalRegistry;
use ubm_mobile::{
    Advertisement, FailureKind, HostOptions, IngressClass, IngressStatus, Instance,
    ManufacturerData, MobileHost, MobilePlatform, OPS, PlatformFailure, PlatformRadio,
    RadioCompletion, RadioIngress, RequestKind, RestoredPeer, WakeSink,
};

#[test]
fn terminal_evidence_producer_operations_are_public_mobile_wire_operations() {
    for operation in [
        "terminal-evidence.reserve",
        "terminal-evidence.commit",
        "terminal-evidence.read",
        "terminal-evidence.release",
    ] {
        assert!(OPS.contains(&operation), "missing {operation}");
    }
}

fn terminal_scope_utf16le_with_unpaired_manager(
    producer: &str,
    operation_id: &str,
    incarnation: &str,
) -> String {
    let mut manager = "manager-".encode_utf16().collect::<Vec<_>>();
    manager.push(0xd83d);
    let fields = [
        producer.encode_utf16().collect::<Vec<_>>(),
        manager,
        operation_id.encode_utf16().collect::<Vec<_>>(),
        incarnation.encode_utf16().collect::<Vec<_>>(),
    ];
    let mut bytes =
        Vec::with_capacity(16 + fields.iter().map(|field| field.len() * 2).sum::<usize>());
    for field in &fields {
        bytes.extend_from_slice(
            &u32::try_from(field.len())
                .expect("test scope fits u32")
                .to_le_bytes(),
        );
    }
    for field in &fields {
        for unit in field {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    ubm_mobile::wire::encode_base64(&bytes)
}

fn polar_advertisement() -> RadioIngress {
    RadioIngress::Advertisement(Advertisement {
        capture_timestamp_ms: None,
        cached_name: None,
        peer_id: POLAR.to_owned(),
        address: Some(POLAR.to_owned()),
        local_name: Some("Polar H10 1234".to_owned()),
        rssi: Some(-58),
        tx_power_level: None,
        service_uuids: vec!["180D".to_owned()],
        manufacturer_data: vec![ManufacturerData {
            company_id: 0x006b,
            payload: vec![0x00, 0x80, 0xff],
        }],
        service_data: Vec::new(),
        ..Advertisement::default()
    })
}

fn hr_value(bytes: &[u8], epoch: u64) -> RadioIngress {
    RadioIngress::Notification {
        receipt: None,
        instance: Instance {
            peer_id: POLAR.to_owned(),
            service_uuid: HR_SERVICE.to_owned(),
            service_occurrence: 0,
            characteristic_uuid: HR_MEASUREMENT.to_owned(),
            characteristic_occurrence: 0,
        },
        epoch,
        value: bytes.to_vec(),
    }
}

fn enable_epoch(radio: &Scripted) -> u64 {
    radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|request| match request {
            ubm_mobile::RadioRequest::EnableNotifications { epoch, .. } => Some(*epoch),
            _ => None,
        })
        .expect("an enable was issued")
}

async fn connect(session: &ubm_mobile::MobileSession, op: &str) -> Value {
    ok(&call(
        session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": op}).to_string(),
    )
    .await)
}

async fn counters(session: &ubm_mobile::MobileSession) -> Value {
    ok(&call(session, "counters.describe", "{}").await)
}

#[tokio::test]
async fn subrate_reports_runtime_availability_and_requests_all_modes_without_inventing_observations()
 {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::RequestSubrate { .. } => {
            Reply::Now(RadioCompletion::Accepted(true))
        }
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("subrate").unwrap();
    assert_eq!(
        ok(&call(&session, "connection.control-capabilities", "{}").await),
        json!({"subrate": false})
    );
    connect(&session, "subrate-connect").await;
    let request = |mode: &str| {
        let phase = if radio.subrate_available.load(Ordering::SeqCst) {
            "available"
        } else {
            "unavailable"
        };
        json!({"peerId": POLAR, "lease": "lease-1", "operationId": format!("subrate-{phase}-{mode}"), "mode": mode}).to_string()
    };
    let refusal = call(
        &session,
        "connection.request-subrate",
        &request("low-power"),
    )
    .await;
    assert_eq!(failure(&refusal).0["code"], "capability.unsupported");
    assert_eq!(radio.count(RequestKind::RequestSubrate), 0);
    radio.subrate_available.store(true, Ordering::SeqCst);
    assert_eq!(
        ok(&call(&session, "connection.control-capabilities", "{}").await),
        json!({"subrate": true})
    );
    for mode in ["default", "low-latency", "low-power", "high-throughput"] {
        assert_eq!(
            ok(&call(&session, "connection.request-subrate", &request(mode)).await),
            json!({"accepted": true})
        );
    }
    assert_eq!(radio.count(RequestKind::RequestSubrate), 4);
    assert_eq!(
        failure(
            &call(
                &session,
                "connection.request-subrate",
                &request("system-update")
            )
            .await
        )
        .0["code"],
        "argument.invalid"
    );
    assert_eq!(radio.count(RequestKind::RequestSubrate), 4);
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

#[tokio::test]
async fn apple_subrate_never_dispatches_an_android_control() {
    let radio = Scripted::polar();
    radio.subrate_available.store(true, Ordering::SeqCst);
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("subrate-apple").unwrap();
    assert_eq!(
        ok(&call(&session, "connection.control-capabilities", "{}").await),
        json!({"subrate": false})
    );
    let refusal = call(
        &session,
        "connection.request-subrate",
        &json!({"peerId": POLAR,"lease":"lease-1","operationId":"s","mode":"default"}).to_string(),
    )
    .await;
    assert_eq!(failure(&refusal).0["code"], "capability.unsupported");
    assert_eq!(radio.count(RequestKind::RequestSubrate), 0);
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

#[tokio::test]
async fn subrate_preserves_bluetooth_status_codes_without_fabricating_gatt_status() {
    let radio = Scripted::polar();
    radio.subrate_available.store(true, Ordering::SeqCst);
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("subrate-status").unwrap();
    connect(&session, "connect").await;
    for (status, code) in [
        (1, "adapter.powered-off"),
        (2, "permission.restricted"),
        (6, "permission.denied"),
        (11, "capability.unsupported"),
        (3, "platform.failure"),
        (777, "platform.failure"),
    ] {
        radio.set_responder(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::RequestSubrate { .. } => {
                Reply::Now(ubm_mobile::subrate_status_completion(status))
            }
            other => polar_responder(other),
        }));
        let answer = call(&session, "connection.request-subrate", &json!({"peerId":POLAR,"lease":"lease-1","operationId":format!("status-{status}"),"mode":"default"}).to_string()).await;
        let error = failure(&answer).0;
        assert_eq!(error["code"], code);
        assert_eq!(error["platform"]["domain"], "android");
        assert_eq!(
            error["platform"]["metadata"]["androidBluetoothStatus"],
            status
        );
        assert_eq!(
            error["platform"]["metadata"]["nativeDomain"],
            "android.bluetooth.BluetoothStatusCodes"
        );
        assert!(
            error["platform"]["metadata"]
                .get("androidGattStatus")
                .is_none()
        );
    }
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

#[tokio::test]
async fn encryption_source_failure_is_typed_and_survives_reconciliation() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("encryption-source").unwrap();
    let failure = PlatformFailure {
        native_domain: Some("android.bluetooth.HciEncryptionChange".into()),
        native_code: Some(5),
        native_name: Some("ENCRYPTION_CHANGE_FAILED".into()),
        ..PlatformFailure::new(FailureKind::Platform, "controller encryption failure")
    };
    assert_eq!(
        host.ingest(RadioIngress::SecurityFailed {
            peer_id: Some(POLAR.into()),
            failure
        }),
        IngressStatus::Accepted
    );
    let records = drain_until(&session, |r| !of_type(r, "security-failed").is_empty()).await;
    let report = of_type(&records, "security-failed")[0];
    assert_eq!(report["error"]["code"], "platform.failure");
    assert_eq!(
        report["error"]["platform"]["metadata"]["androidEncryptionStatus"],
        5
    );
    let snapshot = ok(&call(&session, "session.reconcile", "{}").await);
    assert_eq!(snapshot["securityFailures"][0]["error"], report["error"]);
    assert!(snapshot["security"].as_array().unwrap().is_empty());
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => {
            Reply::Now(RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Unsupported,
                secure_connections: ubm_mobile::SecureConnectionsState::Unsupported,
                pairing_possible: Some(true),
            }))
        }
        other => polar_responder(other),
    }));
    // Explicit retry recovers without requiring another bond/encryption event.
    ok(&call(
        &session,
        "security.state",
        &json!({"peerId": POLAR, "operationId": "healthy-retry"}).to_string(),
    )
    .await);
    let recovered = ok(&call(&session, "session.reconcile", "{}").await);
    assert!(recovered["securityFailures"].as_array().unwrap().is_empty());
    assert_eq!(recovered["security"].as_array().unwrap().len(), 1);
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

#[tokio::test]
async fn shared_topology_gatt_uses_only_the_calling_mobile_sessions_lease() {
    for platform in [MobilePlatform::Android, MobilePlatform::Apple] {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, platform).await;
        let a = host.open_session("owner-a").unwrap();
        let b = host.open_session("owner-b").unwrap();
        let stranger = host.open_session("stranger").unwrap();
        connect(&a, "connect-a").await;
        ok(&call(
            &a,
            "gatt.discover",
            &json!({"peerId":POLAR,"lease":"lease-1","operationId":"discover-a"}).to_string(),
        )
        .await);
        connect(&b, "connect-b").await;
        let before = radio.kinds();
        let denied = parse(
            &call(
                &stranger,
                "gatt.read",
                &json!({"peerId":POLAR,"selector":selector(),"operationId":"foreign-read"})
                    .to_string(),
            )
            .await,
        );
        assert_eq!(denied["error"]["code"], "ownership.denied");
        assert_eq!(
            radio.kinds(),
            before,
            "a foreign session must not use another session's topology lease"
        );
        ok(&call(
            &b,
            "gatt.read",
            &json!({"peerId":POLAR,"selector":selector(),"operationId":"b-read"}).to_string(),
        )
        .await);
        assert_eq!(
            ok(&call(&a, "session.dispose", "{}").await)["state"],
            "released"
        );
        ok(&call(
            &b,
            "gatt.read",
            &json!({"peerId":POLAR,"selector":selector(),"operationId":"b-read-after-a"})
                .to_string(),
        )
        .await);
        assert_eq!(
            ok(&call(&b, "session.dispose", "{}").await)["state"],
            "released"
        );
        assert_eq!(
            ok(&call(&stranger, "session.dispose", "{}").await)["state"],
            "released"
        );
        assert_eq!(parse(&host.shutdown().await)["state"], "released");
    }
}

#[tokio::test]
async fn failed_ingress_worker_closes_admission_and_retains_its_cleanup_result() {
    let radio = Scripted::polar();
    let (host, wakes) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("ordinary").unwrap();
    connect(&session, "fatal-connect").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId":POLAR,"lease":"lease-1","operationId":"fatal-discover"}).to_string(),
    )
    .await);
    ok(&call(&session, "gatt.subscribe", &json!({"peerId":POLAR,"selector":selector(),"consumer":"fatal-consumer","deliveryMode":"require-notification","operationId":"fatal-subscribe"}).to_string()).await);
    let initial = parse(&session.drain(64, 65536));
    assert!(initial.is_object());
    wakes.panic_next.store(true, Ordering::SeqCst);
    host.ingest(RadioIngress::Dropped {
        class: IngressClass::Control,
        detail: "test".into(),
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if host
                .ingress_failure()
                .is_some_and(|failure| failure.get("cleanup").is_some())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(host.open_session("after-failure").is_err());
    let outcome = parse(&call(&session, "adapter.state", "{}").await);
    assert_eq!(outcome["ok"], false);
    assert_eq!(outcome["error"]["code"], "lifecycle.destroyed");
    let retained = host.ingress_failure().unwrap();
    assert_eq!(retained["error"]["code"], "platform.failure");
    assert_eq!(retained["cleanup"]["state"], "released");
    let drain = parse(&session.drain(64, 65536));
    assert!(
        drain.to_string().contains("ingress-drop"),
        "ordinary session must retain failure diagnostics"
    );
    assert!(
        drain.to_string().contains("stream-end") && drain.to_string().contains("fatal-consumer"),
        "owned subscription receives a retained terminal"
    );
    assert_eq!(
        parse(&host.shutdown().await)["state"],
        "released",
        "cleanup remains retryable"
    );
}

/// Two sessions subscribed to one characteristic: their two routes share one
/// value scope. Returns the notification epoch for [`hr_value`].
async fn two_consumers_in_one_scope(
    radio: &Scripted,
    first: &ubm_mobile::MobileSession,
    second: &ubm_mobile::MobileSession,
) -> u64 {
    for (session, consumer) in [(first, "first"), (second, "second")] {
        connect(session, &format!("connect-{consumer}")).await;
        ok(&call(
            session,
            "gatt.discover",
            &json!({"peerId": POLAR, "lease": "lease-1",
                "operationId": format!("discover-{consumer}")})
            .to_string(),
        )
        .await);
        ok(&call(
            session,
            "gatt.subscribe",
            &json!({"peerId": POLAR, "selector": selector(), "consumer": consumer,
                "deliveryMode": "require-notification",
                "operationId": format!("sub-{consumer}")})
            .to_string(),
        )
        .await);
    }
    enable_epoch(radio)
}

#[tokio::test]
async fn native_receipt_is_captured_before_drain_and_shared_without_retiming() {
    let mut previous_clock = None;
    for platform in [MobilePlatform::Android, MobilePlatform::Apple] {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, platform).await;
        let first = host.open_session("receipt-first").unwrap();
        let second = host.open_session("receipt-second").unwrap();
        let epoch = two_consumers_in_one_scope(&radio, &first, &second).await;
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.0;
        host.ingest(hr_value(&[0x00, 0x55], epoch));
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.0;
        tokio::time::sleep(Duration::from_millis(25)).await;
        let a = drain_until(&first, |records| !of_type(records, "value").is_empty()).await;
        let b = drain_until(&second, |records| !of_type(records, "value").is_empty()).await;
        let receipt = &of_type(&a, "value")[0]["receipt"];
        assert_eq!(receipt, &of_type(&b, "value")[0]["receipt"]);
        assert_eq!(receipt["origin"], "native");
        let utc = receipt["receivedAtUtcMs"].as_f64().unwrap();
        assert!(
            utc >= before && utc <= after,
            "receipt must predate the delayed drain"
        );
        assert!(receipt["receivedAtMonotonicMs"].as_f64().unwrap() >= 0.0);
        let clock = receipt["clockId"].as_str().unwrap().to_owned();
        assert!(!clock.is_empty());
        assert_ne!(
            previous_clock.as_ref(),
            Some(&clock),
            "host epochs cannot share a reset monotonic identity"
        );
        previous_clock = Some(clock);
        assert_eq!(parse(&host.shutdown().await)["state"], "released");
    }
}

/// The value payloads of `records`, in order.
fn value_payloads(records: &[Value]) -> Vec<String> {
    of_type(records, "value")
        .into_iter()
        .map(|record| record["valueB64"].as_str().unwrap().to_owned())
        .collect()
}

// Past one commit group, so a backlog cannot be drained in a single turn.
const GROUP_PAST_BURST: u8 = 40;

/// Both consumers of one scope hold the whole burst before the pump runs: the
/// single-threaded runtime does not poll it between the ingests. Returns the
/// consumers each value scope turn committed a group for, in order, without
/// the turns that found nothing to commit.
async fn committed_scope_turns_for_a_burst(
    host: &ubm_mobile::MobileHost,
    radio: &Scripted,
    first: &ubm_mobile::MobileSession,
    second: &ubm_mobile::MobileSession,
) -> Vec<Vec<String>> {
    let epoch = two_consumers_in_one_scope(radio, first, second).await;
    for sequence in 0..GROUP_PAST_BURST {
        host.ingest(hr_value(&[sequence], epoch));
    }
    let first_records = drain_until(first, |records| {
        of_type(records, "value").len() == GROUP_PAST_BURST as usize
    })
    .await;
    let second_records = drain_until(second, |records| {
        of_type(records, "value").len() == GROUP_PAST_BURST as usize
    })
    .await;
    assert_eq!(
        value_payloads(&first_records),
        value_payloads(&second_records)
    );
    assert!(
        of_type(&first_records, "stream-end").is_empty()
            && of_type(&second_records, "stream-end").is_empty(),
        "neither consumer overflows while the other is drained"
    );
    host.scope_turns()
        .into_iter()
        .filter(|turn| !turn.is_empty())
        .collect()
}

/// A route that committed a group goes behind the scope's other routes, so a
/// consumer with a standing backlog cannot keep the other one unpolled while
/// its own core queue overflows.
#[tokio::test]
async fn a_busy_consumer_does_not_keep_the_other_unpolled() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let first = host.open_session("first").expect("first session");
    let second = host.open_session("second").expect("second session");
    let turns = committed_scope_turns_for_a_burst(&host, &radio, &first, &second).await;
    let order: Vec<&str> = turns.iter().flatten().map(String::as_str).collect();
    // Forty values are a 32-value group and an 8-value group per consumer.
    // Served in order of arrival the groups would be first, first, second,
    // second: the second consumer unpolled until the first backlog was gone.
    assert_eq!(
        order,
        ["first", "second", "first", "second"],
        "consumers alternate while both hold backlog: {turns:?}"
    );
    ok(&call(&first, "session.dispose", "{}").await);
    ok(&call(&second, "session.dispose", "{}").await);
    host.shutdown().await;
}

/// One scope turn commits at most one polled group across its routes, so a
/// queued security or lifecycle signal waits behind one commit, not one per
/// route.
#[tokio::test]
async fn a_value_turn_commits_one_group_across_the_routes_of_its_scope() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let first = host.open_session("first").expect("first session");
    let second = host.open_session("second").expect("second session");
    let turns = committed_scope_turns_for_a_burst(&host, &radio, &first, &second).await;
    assert!(
        turns.iter().all(|turn| turn.len() == 1),
        "a scope turn committed groups for more than one route: {turns:?}"
    );
    assert_eq!(turns.len(), 4, "two groups per consumer: {turns:?}");
    ok(&call(&first, "session.dispose", "{}").await);
    ok(&call(&second, "session.dispose", "{}").await);
    host.shutdown().await;
}

/// The notifications held before a link loss all land, in bounded groups and
/// in order, before the transition record and before the stream end it caused.
/// Nothing is polled between the ingests, so the lifecycle drain finds more
/// than one commit group of values it must keep ahead of the record.
#[tokio::test]
async fn a_lifecycle_transition_retains_every_earlier_value_across_commit_groups() {
    const HELD: u16 = 100;
    struct HoldFirstWake {
        armed: std::sync::atomic::AtomicBool,
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl ubm_mobile::WakeSink for HoldFirstWake {
        fn wake(&self, _: u64) {
            if self.armed.swap(false, Ordering::SeqCst) {
                if self
                    .entered
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .is_err()
                {
                    return; // The test already exited; do not hold its worker.
                }
                // The test has two three-second waits. Leave cleanup margin;
                // dropping its sender releases this worker on every exit.
                match self
                    .resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        panic!("lifecycle test did not release its held worker");
                    }
                }
            }
        }
    }
    let (entered, first_commit) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel();
    let wakes = std::sync::Arc::new(HoldFirstWake {
        armed: std::sync::atomic::AtomicBool::new(false),
        entered: std::sync::Mutex::new(Some(entered)),
        resume: std::sync::Mutex::new(held),
    });
    let radio = Scripted::polar();
    let host = std::sync::Arc::new(
        ubm_mobile::MobileHost::open(
            radio.clone(),
            wakes.clone(),
            ubm_mobile::HostOptions {
                platform: MobilePlatform::Android,
                owner: "lifecycle-test".to_owned(),
                adapter_label: "scripted-adapter".to_owned(),
            },
            tokio::runtime::Handle::current(),
        )
        .await
        .unwrap(),
    );
    radio.bind_host(&host);
    let session = host.open_session("lifecycle").expect("session");
    connect(&session, "connect-lifecycle").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "discover-lifecycle"})
            .to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr",
            "deliveryMode": "require-notification", "operationId": "sub-lifecycle"})
        .to_string(),
    )
    .await);
    let setup = parse(&session.drain(256, 65536));
    assert_eq!(setup["more"], false);
    wakes.armed.store(true, Ordering::SeqCst);
    let epoch = enable_epoch(&radio);
    let sequence_bytes = |sequence: u16| sequence.to_le_bytes().to_vec();
    for sequence in 0..HELD {
        host.ingest(hr_value(&sequence_bytes(sequence), epoch));
    }
    host.ingest(RadioIngress::Connection {
        peer_id: POLAR.to_owned(),
        connected: false,
        status: Some(8),
    });
    // Hold the first value commit's worker until the core has consumed the
    // loss. This fixes the backlog without relying on worker scheduling.
    tokio::time::timeout(Duration::from_secs(3), first_commit)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut probe = 0;
        loop {
            probe += 1;
            let answer = call(
                &session,
                "connection.rssi",
                &json!({
                    "peerId": POLAR, "lease": "lease-1", "operationId": format!("loss-probe-{probe}")
                })
                .to_string(),
            )
            .await;
            if parse(&answer)["ok"] == false {
                assert_eq!(failure(&answer).0["code"], "connection.stale");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(resume);
    let records = drain_until(&session, |records| {
        !of_type(records, "link").is_empty() && !of_type(records, "stream-end").is_empty()
    })
    .await;
    // The host pump uses blocking workers, so the first commit is held above;
    // a single-threaded test runtime alone does not fix their schedule.
    // Keep the coverage guard: the lifecycle drain must retain multiple groups.
    let turn_groups: usize = host.scope_turns().iter().map(Vec::len).sum();
    assert!(
        HELD as usize - turn_groups * ubm_desktop::continuation_journal::APPEND_BATCH_MAX
            > ubm_desktop::continuation_journal::APPEND_BATCH_MAX,
        "the lifecycle drain must hold more than one commit group: {turn_groups} turn groups"
    );
    let kinds: Vec<&str> = records
        .iter()
        .map(|record| record["t"].as_str().unwrap())
        .collect();
    let link = kinds.iter().position(|kind| *kind == "link").unwrap();
    let end = kinds.iter().position(|kind| *kind == "stream-end").unwrap();
    assert!(
        kinds[..link].iter().all(|kind| *kind == "value"),
        "only values precede the transition: {kinds:?}"
    );
    assert_eq!(link, HELD as usize, "every held value precedes the link");
    assert!(
        end > link,
        "the stream end follows its transition: {kinds:?}"
    );
    let expected: Vec<String> = (0..HELD)
        .map(|sequence| ubm_mobile::wire::encode_base64(&sequence_bytes(sequence)))
        .collect();
    assert_eq!(
        value_payloads(&records),
        expected,
        "values keep their order"
    );
    let ordinals: Vec<u64> = records
        .iter()
        .map(|record| record["ordinal"].as_u64().unwrap())
        .collect();
    assert!(
        ordinals.windows(2).all(|pair| pair[0] < pair[1]),
        "ordinals increase"
    );
    let ended = &records[end];
    assert_eq!(ended["consumer"], "hr");
    assert_eq!(ended["reason"], "invalidated");
    ok(&call(&session, "session.dispose", "{}").await);
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuation_quiesce_seals_real_notification_intake_for_handoff() {
    let radio = Scripted::polar();
    let (host, wakes) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("continuation").expect("session");

    connect(&session, "continuation-connect").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "continuation-discover"})
            .to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "continuation-0",
            "deliveryMode": "require-notification", "operationId": "continuation-subscribe"})
        .to_string(),
    )
    .await);
    let audit = observing_hr_session(&host, "cutoff-audit").await;
    let epoch = enable_epoch(&radio);

    // Wake is emitted after `push_data` has retained the record, so this is
    // a real routing fence rather than a timing sleep.
    let target_wakes = || {
        wakes
            .per_session
            .lock()
            .unwrap()
            .get(&session.id())
            .copied()
            .unwrap_or(0)
    };
    let before_wake = target_wakes();
    host.ingest(hr_value(&[0x01], epoch));
    tokio::time::timeout(Duration::from_secs(1), async {
        while target_wakes() == before_wake {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pre-cutoff notification reaches the session outbox");

    let first_seal = ok(&call(&session, "session.quiesce", "{}").await);
    assert_eq!(first_seal["state"], "sealed");
    assert_eq!(first_seal["afterCutoffItems"], 0);
    // Repeating the cutoff is idempotent: it neither reopens intake nor
    // creates a different handoff boundary.
    assert_eq!(
        ok(&call(&session, "session.quiesce", "{}").await),
        first_seal
    );

    host.ingest(hr_value(&[0x02, 0x03], epoch));
    let final_seal = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let sealed = ok(&call(&session, "session.quiesce", "{}").await);
            if sealed["afterCutoffItems"] == 1 {
                return sealed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("post-cutoff notification is explicitly accounted");
    let after_cutoff_bytes = final_seal["afterCutoffBytes"]
        .as_u64()
        .expect("after-cutoff byte accounting is numeric");
    let audited = drain_until(&audit, |records| of_type(records, "value").len() == 2).await;
    let audited_values = of_type(&audited, "value");
    assert_eq!(audited_values[1]["valueB64"], "AgM=");
    let expected_first = notification_body_bytes(audited_values[1], "continuation-0");
    assert_eq!(after_cutoff_bytes, expected_first);

    // The refused post-cutoff value belongs to the handoff receipt. It does
    // not end the old route or manufacture a stream terminal. Drain only the
    // value that crossed the cutoff; waiting for a terminal would wait for an
    // event the contract deliberately does not emit.
    let records = drain_until(&session, |records| !of_type(records, "value").is_empty()).await;
    let values = of_type(&records, "value");
    assert_eq!(
        values.len(),
        1,
        "only the pre-cutoff notification transfers"
    );
    assert_eq!(values[0]["valueB64"], "AQ==");
    assert_eq!(values[0]["receipt"], audited_values[0]["receipt"]);
    assert!(
        of_type(&records, "stream-end").is_empty(),
        "sealed cutoff must not manufacture a terminal: {records:#?}"
    );

    // Later arrivals remain part of the same bounded handoff accounting. Two
    // separate fences make each increment observable and prove the count is
    // cumulative rather than re-counted or silently dropped.
    host.ingest(hr_value(&[0x04], epoch));
    let second_seal = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let sealed = ok(&call(&session, "session.quiesce", "{}").await);
            if sealed["afterCutoffItems"] == 2 {
                return sealed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first later post-cutoff notification is accounted");
    let second_bytes = second_seal["afterCutoffBytes"]
        .as_u64()
        .expect("cumulative after-cutoff bytes are numeric");
    let audited_second = drain_until(&audit, |records| !of_type(records, "value").is_empty()).await;
    let second_value = of_type(&audited_second, "value")[0];
    assert_eq!(second_value["valueB64"], "BA==");
    let expected_second = expected_first + notification_body_bytes(second_value, "continuation-0");
    assert_eq!(second_bytes, expected_second);

    host.ingest(hr_value(&[0x05, 0x06, 0x07], epoch));
    let third_seal = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let sealed = ok(&call(&session, "session.quiesce", "{}").await);
            if sealed["afterCutoffItems"] == 3 {
                return sealed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second later post-cutoff notification is accounted");
    let total_after_cutoff_bytes = third_seal["afterCutoffBytes"]
        .as_u64()
        .expect("final after-cutoff bytes are numeric");
    let audited_third = drain_until(&audit, |records| !of_type(records, "value").is_empty()).await;
    let third_value = of_type(&audited_third, "value")[0];
    assert_eq!(third_value["valueB64"], "BQYH");
    let expected_third = expected_second + notification_body_bytes(third_value, "continuation-0");
    assert_eq!(total_after_cutoff_bytes, expected_third);
    assert!(session.drain(256, 65536).contains("\"records\":[]"));

    let disposed = ok(&call(&session, "session.continuation-dispose", "{}").await);
    assert_eq!(disposed["state"], "released");
    assert_eq!(disposed["failures"], json!([]));
    assert_eq!(disposed["afterCutoffItems"], 3);
    assert_eq!(disposed["afterCutoffBytes"], total_after_cutoff_bytes);
    ok(&call(&audit, "session.dispose", "{}").await);
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polar_h10_script_runs_end_to_end() {
    let radio = Scripted::polar();
    let (host, _wakes) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn-manager").expect("session");
    let baseline = counters(&session).await;

    let scan = ok(&call(
        &session,
        "scan.start",
        &json!({"serviceUuids": ["180D"], "duplicatePolicy": "all", "operationId": "scan-1"})
            .to_string(),
    )
    .await);
    let membership = scan["operationId"]
        .as_str()
        .expect("membership id")
        .to_owned();
    assert_eq!(radio.count(RequestKind::StartScan), 1);
    assert_eq!(host.ingest(polar_advertisement()), IngressStatus::Accepted);
    let records = drain_until(&session, |r| !of_type(r, "adv").is_empty()).await;
    let adv = of_type(&records, "adv")[0];
    assert_eq!(adv["peerId"], POLAR);
    assert_eq!(adv["serviceUuids"], json!([HR_SERVICE]));
    assert_eq!(
        adv["manufacturerData"],
        json!([{"companyId": 0x006b, "payloadB64": "AID/"}])
    );
    assert_eq!(adv["serviceData"], Value::Null);

    let connected = connect(&session, "connect-1").await;
    let generation = connected["connectionGeneration"]
        .as_str()
        .unwrap()
        .to_owned();
    let tree = ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "discover-1"}).to_string(),
    )
    .await);
    assert_eq!(tree["connectionGeneration"], generation.as_str());
    assert_eq!(tree["services"][0]["uuid"], HR_SERVICE);
    assert_eq!(
        tree["services"][0]["characteristics"][0]["uuid"],
        HR_MEASUREMENT
    );
    assert_eq!(
        tree["services"][0]["characteristics"][0]["properties"],
        0x08
    );
    assert_eq!(
        tree["services"][0]["characteristics"][0]["descriptors"],
        json!([{"uuid": CCCD, "occurrence": 0}])
    );

    let subscribed = ok(&call(
        &session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr",
                    "deliveryMode": "require-notification", "operationId": "sub-1"})
        .to_string(),
    )
    .await);
    assert_eq!(
        subscribed,
        json!({"consumer": "hr", "delivery": "notification"})
    );
    let epoch = enable_epoch(&radio);
    host.ingest(hr_value(&[0x00, 0x55], epoch));
    host.ingest(hr_value(&[0x10, 0x55, 0x20, 0x03], epoch));
    let records = drain_until(&session, |r| of_type(r, "value").len() == 2).await;
    let values: Vec<&str> = of_type(&records, "value")
        .iter()
        .map(|r| r["valueB64"].as_str().unwrap())
        .collect();
    assert_eq!(values, ["AFU=", "EFUgAw=="]);
    assert!(
        of_type(&records, "value")
            .iter()
            .all(|r| r["delivery"] == "notification")
    );

    // Idle link loss reported by the OS.
    host.ingest(RadioIngress::Connection {
        peer_id: POLAR.to_owned(),
        connected: false,
        status: Some(8),
    });
    let records = drain_until(&session, |r| {
        !of_type(r, "link").is_empty() && !of_type(r, "stream-end").is_empty()
    })
    .await;
    let link = of_type(&records, "link")[0];
    assert_eq!(link["reason"], "peer");
    assert_eq!(link["connectionGeneration"], generation.as_str());
    let end = of_type(&records, "stream-end")[0];
    assert_eq!(end["consumer"], "hr");
    assert_eq!(end["reason"], "invalidated");
    let ordinals: Vec<u64> = records
        .iter()
        .map(|r| r["ordinal"].as_u64().unwrap())
        .collect();
    assert!(
        ordinals.windows(2).all(|w| w[0] < w[1]),
        "ordinals increase"
    );

    ok(&call(&session,
            "gatt.unsubscribe",
            &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr", "operationId": "unsub-1"})
                .to_string(),
        )
        .await);
    ok(&call(
        &session,
        "scan.stop",
        &json!({"operationId": membership}).to_string(),
    )
    .await);
    let disposed = ok(&call(&session, "session.dispose", "{}").await);
    assert_eq!(disposed, json!({"state": "released", "failures": []}));

    let after = {
        let probe = host.open_session("probe").expect("probe session");
        let value = counters(&probe).await;
        ok(&call(&probe, "session.dispose", "{}").await);
        value
    };
    assert_eq!(after["counters"]["physicalCccdEnablements"], 0);
    assert_eq!(after["counters"]["subscriptionConsumers"], 0);
    assert_eq!(after["counters"]["connectionLeases"], 0);
    assert_eq!(after["counters"]["scanConsumers"], 0);
    assert_eq!(after["counters"]["activeScanControllers"], 0);
    assert_eq!(
        after["counters"]["queuedOperations"],
        baseline["counters"]["queuedOperations"]
    );
    assert_eq!(after["native"]["pendingRadioRequests"], 0);
    assert_eq!(
        after["native"]["liveOps"], 0,
        "the probe's own counters call does not count itself"
    );
    assert_eq!(after["process"]["counters"]["connectionLeases"], 0);
    assert_eq!(after["process"]["counters"]["subscriptionConsumers"], 0);
    assert_eq!(after["process"]["native"]["pendingRadioRequests"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_start_accepts_and_retains_terminal_evidence_scope() {
    let Some(directory) =
        recording_test_directory("scan_start_accepts_and_retains_terminal_evidence_scope")
    else {
        return;
    };
    let _ = ubm_mobile::continuation::configure_terminal_evidence_maximum_bytes(65_536);
    let registry = Arc::new(JournalRegistry::default());
    registry
        .configure_directory(&directory)
        .expect("configure private terminal-evidence registry");
    let radio = Scripted::polar();
    let wakes = Arc::new(Wakes::default());
    let host = Arc::new(
        MobileHost::open_with_recording_registry(
            Arc::clone(&radio) as Arc<dyn PlatformRadio>,
            Arc::clone(&wakes) as Arc<dyn WakeSink>,
            HostOptions {
                platform: MobilePlatform::Android,
                owner: "terminal-evidence-scan".into(),
                adapter_label: "scripted".into(),
            },
            tokio::runtime::Handle::current(),
            registry,
        )
        .await
        .expect("open host with durable terminal-evidence registry"),
    );
    radio.bind_host(&host);
    let session = host.open_session("rn-manager").expect("session");
    let raw_scope = terminal_scope_utf16le_with_unpaired_manager("scan", "terminal-scan-1", "1");

    let reservation = ok(&call(
        &session,
        "terminal-evidence.reserve",
        &json!({
            "producer": "scan",
            "maximumBytes": 65_536,
            "formatVersion": 1,
            "scopeUtf16leBase64": raw_scope,
            "scope": {
                "managerId": "manager-\u{fffd}",
                "operationId": "terminal-scan-1",
                "incarnation": "1"
            }
        })
        .to_string(),
    )
    .await);

    let scan = ok(&call(
        &session,
        "scan.start",
        &json!({
            "serviceUuids": [],
            "duplicatePolicy": "all",
            "operationId": "scan-1",
            "terminalEvidenceScope": {
                "managerId": "manager-\u{fffd}",
                "operationId": "terminal-scan-1",
                "incarnation": "1",
                "scopeUtf16leBase64": raw_scope
            }
        })
        .to_string(),
    )
    .await);
    ok(&call(
        &session,
        "scan.stop",
        &json!({"operationId": scan["operationId"]}).to_string(),
    )
    .await);
    let released = ok(&call(
        &session,
        "terminal-evidence.release",
        &json!({"reservationId": reservation["reservationId"]}).to_string(),
    )
    .await);
    assert_eq!(
        released,
        json!({"released": true, "retainedForRecovery": true})
    );
    ok(&call(&session, "session.dispose", "{}").await);
    let recovery = host
        .terminal_evidence_recovery_selected()
        .expect("select retained scan evidence");
    let page = recovery
        .list(8, 65_536)
        .expect("recover stopped scan terminal");
    assert!(!page.more);
    assert_eq!(page.entries.len(), 1);
    let entry = &page.entries[0];
    assert_eq!(entry.scope.operation_id, "terminal-scan-1");
    assert_eq!(entry.scope.incarnation, "1");
    assert_eq!(
        entry
            .scope
            .scope_utf16le
            .as_deref()
            .map(ubm_mobile::wire::encode_base64),
        Some(raw_scope)
    );
    let retained = recovery
        .read(entry, 0, 65_536)
        .expect("read exact retained terminal");
    assert!(retained.done);
    let terminal: Value = serde_json::from_slice(&retained.bytes).expect("retained terminal JSON");
    assert_eq!(terminal["t"], "scan-end");
    assert_eq!(terminal["reason"], "owner-released");
    recovery
        .acknowledge(entry)
        .expect("acknowledge retained terminal");
    assert!(
        recovery
            .list(8, 65_536)
            .expect("list after acknowledgement")
            .entries
            .is_empty()
    );
    recovery.close().expect("release recovery controller");
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

/// A characteristic read reports the radio's own provenance: CoreBluetooth
/// answering a read on a notifying characteristic says the value may be a
/// notification, and the owner carries that verbatim to the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_reports_the_radio_provenance_on_the_wire() {
    for (provenance, wire) in [
        (ubm_mobile::ReadProvenance::ReadResponse, "read-response"),
        (
            ubm_mobile::ReadProvenance::ReadOrNotification,
            "read-or-notification",
        ),
    ] {
        let radio = Scripted::new(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::Read { .. } => Reply::Now(RadioCompletion::Read {
                value: vec![0x0f],
                provenance,
            }),
            ubm_mobile::RadioRequest::Discover { .. } => {
                let mut services = polar_services();
                services[0].characteristics[0].properties.read = true;
                Reply::Now(RadioCompletion::Discovered(services))
            }
            other => polar_responder(other),
        }));
        let (_host, _) = open(&radio, MobilePlatform::Apple).await;
        let session = _host.open_session("rn").unwrap();
        connect(&session, "c").await;
        ok(&call(
            &session,
            "gatt.discover",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
        )
        .await);
        let reply = call(
            &session,
            "gatt.read",
            &json!({"peerId": POLAR, "selector": selector(), "operationId": "r"}).to_string(),
        )
        .await;
        assert_eq!(ok(&reply)["valueB64"], "Dw==");
        assert_eq!(ok(&reply)["provenance"], wire);
    }
}

/// A radio that answers a characteristic read without saying what the value
/// is (a bare `Bytes`) is refused as the wrong answer shape: the owner never
/// assumes a provenance the platform did not report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_answered_without_provenance_is_refused() {
    assert!(!RadioCompletion::Bytes(vec![1]).answers(RequestKind::Read));
    assert!(
        RadioCompletion::Read {
            value: vec![1],
            provenance: ubm_mobile::ReadProvenance::ReadResponse,
        }
        .answers(RequestKind::Read)
    );
    assert!(RadioCompletion::Bytes(vec![1]).answers(RequestKind::ReadDescriptor));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_targets_exactly_one_operation() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Read { .. } => Reply::Hold,
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            services[0].characteristics[0].properties.read = true;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    let read =
        |id: &str| json!({"peerId": POLAR, "selector": selector(), "operationId": id}).to_string();
    let first = tokio::spawn({
        let session = session.clone();
        let args = read("read-a");
        async move { call(&session, "gatt.read", &args).await }
    });
    // read-a reaches the radio before read-b exists, so the cancelled op is
    // the one in flight (spawned tasks otherwise start in any order).
    wait_for(|| !radio.held_of(RequestKind::Read).is_empty()).await;
    let second = tokio::spawn({
        let session = session.clone();
        let args = read("read-b");
        async move { call(&session, "gatt.read", &args).await }
    });
    // The core may queue the second read behind the first (one GATT op in
    // flight per link); either way exactly the cancelled op is cancelled.
    let first_held = radio.held_of(RequestKind::Read)[0];
    let first_is_a = matches!(
        radio.held.lock().unwrap().get(&first_held),
        Some(ubm_mobile::RadioRequest::Read { .. })
    );
    assert!(first_is_a);
    let cancelled = ok(&call(
        &session,
        "op.cancel",
        &json!({"operationId": "read-a"}).to_string(),
    )
    .await);
    assert_eq!(cancelled["state"], "cancellation-requested");
    let (error, _) = failure(&first.await.unwrap());
    assert_eq!(error["code"], "operation.aborted");
    let cancels = radio.cancels.lock().unwrap().clone();
    assert_eq!(cancels.len(), 1, "exactly one platform cancel");
    wait_for(|| {
        radio
            .held_of(RequestKind::Read)
            .iter()
            .any(|id| !cancels.contains(id))
    })
    .await;
    let other = *radio
        .held_of(RequestKind::Read)
        .iter()
        .find(|id| !cancels.contains(id))
        .unwrap();
    radio.answer(
        other,
        RadioCompletion::Read {
            value: vec![7],
            provenance: ubm_mobile::ReadProvenance::ReadResponse,
        },
    );
    let second = second.await.unwrap();
    assert_eq!(ok(&second)["valueB64"], "Bw==");
    assert_eq!(ok(&second)["provenance"], "read-response");
    // A late answer for the cancelled request is counted, not dropped.
    assert_eq!(
        radio.answer(
            cancels[0],
            RadioCompletion::Read {
                value: vec![1],
                provenance: ubm_mobile::ReadProvenance::ReadResponse,
            }
        ),
        ubm_mobile::CompletionStatus::Late
    );
    assert_eq!(host.radio_counters().late_completions, 1);
    let again = ok(&call(
        &session,
        "op.cancel",
        &json!({"operationId": "read-b"}).to_string(),
    )
    .await);
    assert_eq!(again["state"], "already-terminal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_before_admission_has_zero_effects() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let ack = ok(&call(
        &session,
        "op.cancel",
        &json!({"operationId": "early"}).to_string(),
    )
    .await);
    assert_eq!(ack["state"], "cancellation-requested");
    let before = radio.requests.lock().unwrap().len();
    let (error, commit) = failure(
        &call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "l", "operationId": "early"}).to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "operation.aborted");
    assert_eq!(commit, Value::Null);
    assert_eq!(
        radio.requests.lock().unwrap().len(),
        before,
        "no radio request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_receipts_report_what_the_platform_did() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Write {
            with_response: true,
            value,
            ..
        } if value == &[9] => Reply::Hold,
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    let write = |value: &str, mode: &str, id: &str| {
        json!({"peerId": POLAR, "selector": selector(), "valueB64": value, "mode": mode, "operationId": id})
            .to_string()
    };
    // Scripted HR characteristic is notify-only; the core checks write
    // properties, so these writes exercise the admission path honestly.
    let text = call(
        &session,
        "gatt.write",
        &write("AQ==", "without-response", "w1"),
    )
    .await;
    let envelope = parse(&text);
    if envelope["ok"] == true {
        assert_eq!(envelope["value"]["commitState"], "unknown");
    } else {
        assert_eq!(
            envelope["commit"], "not-dispatched",
            "refused before the radio: {text}"
        );
    }
    // Malformed base64 never reaches the radio.
    let before = radio.count(RequestKind::Write);
    let (error, commit) =
        failure(&call(&session, "gatt.write", &write("AQ=", "with-response", "w2")).await);
    assert_eq!(error["code"], "argument.invalid");
    assert_eq!(commit, "not-dispatched");
    assert_eq!(radio.count(RequestKind::Write), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_commit_is_uncertain_after_dispatch_and_confirmed_on_response() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Write { value, .. } if value == &[9] => Reply::Hold,
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            services[0].characteristics[0].properties.write = true;
            services[0].characteristics[0]
                .properties
                .write_without_response = true;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    let write = |value: &str, mode: &str, id: &str| {
        json!({"peerId": POLAR, "selector": selector(), "valueB64": value, "mode": mode, "operationId": id})
            .to_string()
    };
    let confirmed = ok(&call(
        &session,
        "gatt.write",
        &write("AQ==", "with-response", "w1"),
    )
    .await);
    assert_eq!(confirmed["commitState"], "confirmed");
    let unknown = ok(&call(
        &session,
        "gatt.write",
        &write("AQ==", "without-response", "w2"),
    )
    .await);
    assert_eq!(unknown["commitState"], "unknown");

    let pending = tokio::spawn({
        let session = session.clone();
        let args = write("CQ==", "with-response", "w3");
        async move { call(&session, "gatt.write", &args).await }
    });
    wait_for(|| !radio.held_of(RequestKind::Write).is_empty()).await;
    ok(&call(
        &session,
        "op.cancel",
        &json!({"operationId": "w3"}).to_string(),
    )
    .await);
    let (error, commit) = failure(&pending.await.unwrap());
    assert_eq!(error["code"], "operation.aborted");
    assert_eq!(commit, "uncertain", "the write reached the platform");

    // A platform GATT failure after dispatch is uncertain too.
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Write { .. } => {
            Reply::Now(RadioCompletion::Failed(PlatformFailure {
                gatt_status: Some(133),
                ..PlatformFailure::new(FailureKind::GattStatus, "GATT_ERROR")
            }))
        }
        other => polar_responder(other),
    }));
    let (error, commit) = failure(
        &call(
            &session,
            "gatt.write",
            &write("AQ==", "with-response", "w4"),
        )
        .await,
    );
    assert_eq!(error["code"], "platform.failure", "legacy identity (113)");
    assert_eq!(commit, "uncertain");
    assert_eq!(error["platform"]["metadata"]["androidGattStatus"], 133);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_reports_release_failures_and_retries() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Disconnect { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::new(FailureKind::Platform, "stack refused disconnect"),
        )),
        other => polar_responder(other),
    }));
    let disposed = ok(&call(&session, "session.dispose", "{}").await);
    assert_eq!(disposed["state"], "release-failed");
    assert_eq!(disposed["failures"][0]["resourceKind"], "connection");
    radio.set_responder(Box::new(polar_responder));
    let retried = ok(&call(&session, "session.dispose", "{}").await);
    assert_eq!(retried["state"], "released");
    assert!(
        host.session(session.id()).is_none(),
        "released session is gone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disposal_settles_after_an_admitted_operation_finishes() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::AdapterState { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let pending = tokio::spawn({
        let session = session.clone();
        async move { call(&session, "adapter.state", "{}").await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while radio.held_of(RequestKind::AdapterState).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ordinary operation is admitted");
    let disposing = tokio::spawn({
        let session = session.clone();
        async move { call(&session, "session.dispose", "{}").await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let response = parse(&call(&session, "peers.known", "{}").await);
            if response["error"]["code"] == "lifecycle.destroyed" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disposal closed ordinary admission before held work finishes");
    radio.answer(
        radio.held_of(RequestKind::AdapterState)[0],
        RadioCompletion::Adapter(adapter_on()),
    );
    ok(&pending.await.unwrap());
    let result = tokio::time::timeout(Duration::from_secs(1), disposing)
        .await
        .expect("disposal wakes when ordinary work drains")
        .unwrap();
    assert_eq!(ok(&result)["state"], "released");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_disposal_calls_share_one_failed_attempt_then_retry() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "connect-before-disposal").await;
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Disconnect { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let (first_tx, first_rx) = tokio::sync::oneshot::channel();
    session.invoke(
        "session.dispose",
        "{}",
        Box::new(move |result| {
            let _ = first_tx.send(result);
        }),
    );
    let (second_tx, second_rx) = tokio::sync::oneshot::channel();
    session.invoke(
        "session.continuation-dispose",
        "{}",
        Box::new(move |result| {
            let _ = second_tx.send(result);
        }),
    );
    let held = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(id) = radio.held_of(RequestKind::Disconnect).first() {
                break *id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("one disposal owns the native disconnect");
    radio.answer(
        held,
        RadioCompletion::Failed(PlatformFailure::new(
            FailureKind::Platform,
            "disconnect refused",
        )),
    );
    let first = ok(&tokio::time::timeout(Duration::from_secs(1), first_rx)
        .await
        .unwrap()
        .unwrap());
    let second = ok(&tokio::time::timeout(Duration::from_secs(1), second_rx)
        .await
        .unwrap()
        .unwrap());
    assert_eq!(first["state"], "release-failed");
    assert_eq!(second["state"], "release-failed");
    assert_eq!(first["failures"], second["failures"]);
    assert_eq!(radio.count(RequestKind::Disconnect), 1);
    radio.set_responder(Box::new(polar_responder));
    assert_eq!(
        ok(&call(&session, "session.dispose", "{}").await)["state"],
        "released"
    );
    assert_eq!(radio.count(RequestKind::Disconnect), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_fires_once_per_armed_period() {
    let radio = Scripted::polar();
    let (host, wakes) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    ok(&call(
        &session,
        "scan.start",
        &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s"}).to_string(),
    )
    .await);
    for _ in 0..20 {
        host.ingest(polar_advertisement());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        wakes.count.load(Ordering::SeqCst),
        1,
        "20 records, one wake"
    );
    let records = drain_until(&session, |r| of_type(r, "adv").len() == 20).await;
    assert_eq!(records.len(), 20);
    let empty = parse(&session.drain(256, 65536));
    assert_eq!(
        empty,
        json!({"more": false, "records": [], "controlLost": 0})
    );
    host.ingest(polar_advertisement());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        wakes.count.load(Ordering::SeqCst),
        2,
        "re-armed after the empty drain"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_session_costs_nothing() {
    let radio = Scripted::polar();
    let (host, wakes) = open(&radio, MobilePlatform::Android).await;
    let _session = host.open_session("rn").unwrap();
    let before = radio.requests.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        radio.requests.lock().unwrap().len(),
        before,
        "no polling requests"
    );
    assert_eq!(wakes.count.load(Ordering::SeqCst), 0, "no wakes while idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_overflow_is_counted_and_surfaced() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let dropped = host.ingest(RadioIngress::Dropped {
        class: IngressClass::Advertisement,
        detail: "manufacturer section shorter than a company id".to_owned(),
    });
    assert_eq!(dropped, IngressStatus::Dropped(IngressClass::Advertisement));
    // Malformed advertisement (RSSI outside i8) is refused and counted.
    let mut bad = match polar_advertisement() {
        RadioIngress::Advertisement(adv) => adv,
        _ => unreachable!(),
    };
    bad.rssi = Some(300);
    assert_eq!(
        host.ingest(RadioIngress::Advertisement(bad)),
        IngressStatus::Dropped(IngressClass::Advertisement)
    );
    let records = drain_until(&session, |r| {
        of_type(r, "ingress-drop")
            .iter()
            .map(|d| d["count"].as_u64().unwrap())
            .sum::<u64>()
            == 2
    })
    .await;
    assert_eq!(
        of_type(&records, "ingress-drop")[0]["class"],
        "advertisement"
    );
    let counters = counters(&session).await;
    assert_eq!(
        counters["process"]["native"]["ingressDrops"]["advertisement"],
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversize_and_malformed_args_fail_before_effects() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let before = radio.requests.lock().unwrap().len();
    let huge = "A".repeat(ubm_mobile::wire::MAX_BASE64_LENGTH + 4);
    let (error, commit) = failure(
        &call(
            &session,
            "gatt.write",
            &json!({"peerId": POLAR, "selector": selector(), "valueB64": huge,
                        "mode": "with-response", "operationId": "big"})
            .to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "bytes.too-large");
    assert_eq!(commit, "not-dispatched");
    let (error, _) = failure(&call(&session, "gatt.read", "{\"peerId\":1}").await);
    assert_eq!(error["code"], "argument.invalid");
    let (error, _) = failure(
        &call(
            &session,
            "gatt.read",
            &json!({"peerId": POLAR, "operationId": "r",
                        "selector": {"serviceUuid": "180D", "serviceOccurrence": 1.5,
                                     "characteristicUuid": "2A37", "characteristicOccurrence": 0}})
            .to_string(),
        )
        .await,
    );
    assert_eq!(
        error["code"], "argument.invalid",
        "fractional occurrence refused"
    );
    let (error, _) = failure(&call(&session, "no.such-op", "{}").await);
    assert_eq!(error["code"], "argument.invalid");
    assert_eq!(radio.requests.lock().unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_share_one_scan_and_one_radio() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let a = host.open_session("manager-a").unwrap();
    let b = host.open_session("manager-b").unwrap();
    ok(&call(
        &a,
        "scan.start",
        &json!({"serviceUuids": ["180D"], "duplicatePolicy": "all", "operationId": "s"})
            .to_string(),
    )
    .await);
    ok(&call(
        &b,
        "scan.start",
        &json!({"serviceUuids": ["180D"], "duplicatePolicy": "all", "operationId": "s"})
            .to_string(),
    )
    .await);
    assert_eq!(
        radio.count(RequestKind::StartScan),
        1,
        "the second manager joins"
    );
    host.ingest(polar_advertisement());
    drain_until(&a, |r| !of_type(r, "adv").is_empty()).await;
    drain_until(&b, |r| !of_type(r, "adv").is_empty()).await;
    // Widening to a broad scan restarts the physical scan once.
    let c = host.open_session("manager-c").unwrap();
    ok(&call(
        &c,
        "scan.start",
        &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s"}).to_string(),
    )
    .await);
    assert_eq!(radio.count(RequestKind::StartScan), 2);
    assert_eq!(radio.count(RequestKind::StopScan), 1);
    for session in [&a, &b, &c] {
        ok(&call(session, "session.dispose", "{}").await);
    }
    assert_eq!(
        radio.count(RequestKind::StopScan),
        2,
        "last member stops the scan"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_peers_are_listed_and_adopted_by_connect() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    host.ingest(RadioIngress::Restored {
        peers: vec![RestoredPeer {
            peer_id: "5B7C1A2E-0000-4000-8000-000000000001".to_owned(),
            name: Some("Polar H10".to_owned()),
            connected: true,
        }],
    });
    let session = host.open_session("rn").unwrap();
    let restored = ok(&call(&session, "peers.restored", "{}").await);
    assert_eq!(restored[0]["source"], "restored");
    assert_eq!(restored[0]["name"], "Polar H10");
    let adopted = ok(&call(&session,
            "connection.connect",
            &json!({"peerId": "5B7C1A2E-0000-4000-8000-000000000001", "lease": "l", "operationId": "c"})
                .to_string(),
        )
        .await);
    assert!(adopted["connectionGeneration"].is_string());
    let connected = ok(&call(
        &session,
        "peers.connected",
        &json!({"services":[HR_SERVICE],"operationId":"system-inventory"}).to_string(),
    )
    .await);
    assert_eq!(connected.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_refuses_android_only_controls_before_effects() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    let before = radio.requests.lock().unwrap().len();
    for (op, args) in [
        (
            "connection.request-mtu",
            json!({"peerId": POLAR, "lease": "l", "mtu": 247, "operationId": "m"}),
        ),
        (
            "connection.request-priority",
            json!({"peerId": POLAR, "lease": "l", "priority": "balanced", "operationId": "p"}),
        ),
        (
            "scan.start",
            json!({"serviceUuids": [], "duplicatePolicy": "all", "platform": {"mode": "balanced"}, "operationId": "s"}),
        ),
    ] {
        let (error, _) = failure(&call(&session, op, &args.to_string()).await);
        assert_eq!(error["code"], "capability.unsupported", "{op}");
    }
    assert_eq!(radio.requests.lock().unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_when_available_connects_without_android_auto_connect() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    let connected = ok(&call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "l", "intent": "when-available", "operationId": "c"})
            .to_string(),
    )
    .await);
    assert!(connected["connectionGeneration"].is_string());
    let auto = radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .find_map(|request| match request {
            ubm_mobile::RadioRequest::Connect { auto_connect, .. } => Some(*auto_connect),
            _ => None,
        });
    assert_eq!(
        auto,
        Some(false),
        "a pending CoreBluetooth connect is not Android autoConnect"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_link_controls_reach_the_radio() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let rssi = ok(&call(
        &session,
        "connection.rssi",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "r"}).to_string(),
    )
    .await);
    assert_eq!(rssi["rssi"], -61);
    let mtu = ok(&call(
        &session,
        "connection.request-mtu",
        &json!({"peerId": POLAR, "lease": "lease-1", "mtu": 247, "operationId": "m"}).to_string(),
    )
    .await);
    assert_eq!(mtu["mtu"], 247);
    let (error, _) = failure(
        &call(
            &session,
            "connection.request-mtu",
            &json!({"peerId": POLAR, "lease": "other", "mtu": 247, "operationId": "m2"})
                .to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "ownership.denied");
}

#[tokio::test(start_paused = true)]
async fn shutdown_reports_a_platform_that_never_answers_close() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Close { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let record = parse(&host.shutdown().await);
    assert_eq!(record["state"], "release-failed", "{record}");
    assert_eq!(record["failures"][0]["resourceKind"], "radio");
    assert_eq!(record["failures"][0]["code"], "operation.timed-out");
    assert_eq!(host.ingest(polar_advertisement()), IngressStatus::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_the_radio_and_releases() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let record = parse(&host.shutdown().await);
    assert_eq!(record, json!({"state": "released", "failures": []}));
    assert_eq!(radio.count(RequestKind::Close), 1);
    assert_eq!(
        radio.count(RequestKind::Disconnect),
        1,
        "the session's lease was released"
    );
    assert!(
        host.open_session("late").is_err(),
        "no session after shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_connect_leaves_no_stale_intent() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    ok(&call(
        &session,
        "op.cancel",
        &json!({"operationId": "early"}).to_string(),
    )
    .await);
    // Refused before admission: the stage must not leak into the next connect.
    let refused = call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "l", "intent": "when-available", "operationId": "early"})
            .to_string(),
    )
    .await;
    failure(&refused);
    connect(&session, "direct").await;
    let auto = radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .find_map(|request| match request {
            ubm_mobile::RadioRequest::Connect { auto_connect, .. } => Some(*auto_connect),
            _ => None,
        });
    assert_eq!(auto, Some(false), "the direct connect is not autoConnect");
}

async fn wait_for(condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not met in 3 s"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn responder_with(
    notify: bool,
    indicate: bool,
) -> Box<dyn FnMut(&ubm_mobile::RadioRequest) -> Reply + Send> {
    Box::new(move |request| match request {
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            let properties = &mut services[0].characteristics[0].properties;
            properties.notify = notify;
            properties.indicate = indicate;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        ubm_mobile::RadioRequest::EnableNotifications { .. } => Reply::Now(
            RadioCompletion::NotifyEnabled(ubm_desktop::ObservedDelivery::Unknown),
        ),
        other => polar_responder(other),
    })
}

async fn discovered_session(
    radio: &std::sync::Arc<Scripted>,
    platform: MobilePlatform,
) -> (
    std::sync::Arc<ubm_mobile::MobileHost>,
    ubm_mobile::MobileSession,
) {
    let (host, _) = open(radio, platform).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    (host, session)
}

async fn subscribe_with(session: &ubm_mobile::MobileSession, mode: &str, id: &str) -> String {
    call(
        session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": id,
                    "deliveryMode": mode, "operationId": id})
        .to_string(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_refuses_require_indication_where_corebluetooth_enables_notifications() {
    let radio = Scripted::new(responder_with(true, true));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Apple).await;
    let before = radio.count(RequestKind::EnableNotifications);
    let (error, _) = failure(&subscribe_with(&session, "require-indication", "s1").await);
    assert_eq!(error["code"], "capability.limited");
    assert_eq!(error["operation"], "gatt.subscribe.delivery");
    assert_eq!(
        radio.count(RequestKind::EnableNotifications),
        before,
        "no effect"
    );
    // require-notification on the same characteristic is honoured: CoreBluetooth
    // enables notifications when the characteristic can notify.
    let value = ok(&subscribe_with(&session, "require-notification", "s2").await);
    assert_eq!(value["delivery"], "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_allows_require_indication_on_an_indicate_only_characteristic() {
    let radio = Scripted::new(responder_with(false, true));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Apple).await;
    let value = ok(&subscribe_with(&session, "require-indication", "s1").await);
    assert_eq!(value["delivery"], "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_requirement_the_characteristic_lacks_is_refused_on_every_platform() {
    for platform in [MobilePlatform::Android, MobilePlatform::Apple] {
        let radio = Scripted::new(responder_with(false, true));
        let (_host, session) = discovered_session(&radio, platform).await;
        let (error, _) = failure(&subscribe_with(&session, "require-notification", "s1").await);
        assert_eq!(error["code"], "gatt.property-not-supported", "{platform:?}");
        assert_eq!(radio.count(RequestKind::EnableNotifications), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_forwards_a_hard_requirement_to_the_radio() {
    let radio = Scripted::new(responder_with(true, true));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Android).await;
    radio.set_responder(Box::new(polar_responder));
    let value = ok(&subscribe_with(&session, "require-indication", "s1").await);
    assert_eq!(value["delivery"], "indication");
    let requested = radio.requests.lock().unwrap().iter().find_map(|r| match r {
        ubm_mobile::RadioRequest::EnableNotifications { requested, .. } => Some(*requested),
        _ => None,
    });
    assert_eq!(requested, Some(Some(ubm_desktop::DeliveryMode::Indication)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_the_platform_refused_before_sending_is_not_dispatched() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            services[0].characteristics[0]
                .properties
                .write_without_response = true;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        ubm_mobile::RadioRequest::Write { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::not_dispatched(FailureKind::Busy, "write-without-response queue full"),
        )),
        other => polar_responder(other),
    }));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Apple).await;
    let (error, commit) = failure(
        &call(
            &session,
            "gatt.write",
            &json!({"peerId": POLAR, "selector": selector(), "valueB64": "AQ==",
                        "mode": "without-response", "operationId": "w"})
            .to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "platform.failure");
    assert_eq!(error["platform"]["code"], "writeFailed");
    assert_eq!(commit, "not-dispatched", "the platform said it never sent");
    assert_eq!(radio.count(RequestKind::Write), 1);
}

// -- PR210-52: restored peers are adopted once per process -----------------

const RESTORED: &str = "5B7C1A2E-0000-4000-8000-000000000001";

fn restored_ingress(peer_ids: &[&str]) -> RadioIngress {
    RadioIngress::Restored {
        peers: peer_ids
            .iter()
            .map(|peer_id| RestoredPeer {
                peer_id: (*peer_id).to_owned(),
                name: Some("Polar H10".to_owned()),
                connected: true,
            })
            .collect(),
    }
}

async fn claim(session: &ubm_mobile::MobileSession, max_peers: u64) -> String {
    call(
        session,
        "peers.claim-restored",
        &json!({ "maxPeers": max_peers }).to_string(),
    )
    .await
}

fn claimed_ids(value: &Value) -> Vec<String> {
    value["peers"]
        .as_array()
        .expect("peers array")
        .iter()
        .map(|peer| peer["peerId"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_peers_are_claimed_once_per_process_across_managers() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    host.ingest(restored_ingress(&[RESTORED]));
    let first = host.open_session("manager-a").unwrap();
    let second = host.open_session("manager-b").unwrap();

    let claimed = ok(&claim(&second, 1023).await);
    assert_eq!(claimed_ids(&claimed), [RESTORED]);
    assert_eq!(claimed["peers"][0]["source"], "restored");
    // The other manager, and a repeat by the claimant, find nothing left.
    assert!(claimed_ids(&ok(&claim(&first, 1023).await)).is_empty());
    assert!(claimed_ids(&ok(&claim(&second, 1023).await)).is_empty());
    // Listing stays a read: the OS fact is still reported.
    let listed = ok(&call(&first, "peers.restored", "{}").await);
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // A claim survives the claimant's disposal: a later manager in the same
    // process still cannot adopt the peer again (legacy consumed it).
    ok(&call(&second, "session.dispose", "{}").await);
    let third = host.open_session("manager-c").unwrap();
    assert!(claimed_ids(&ok(&claim(&third, 1023).await)).is_empty());

    // A peer the OS restores later is claimable once more.
    host.ingest(restored_ingress(&["5B7C1A2E-0000-4000-8000-000000000002"]));
    wait_for_restored(&first, 2).await;
    let late = ok(&claim(&first, 1023).await);
    assert_eq!(claimed_ids(&late), ["5B7C1A2E-0000-4000-8000-000000000002"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_over_capacity_is_refused_without_consuming() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    host.ingest(restored_ingress(&[
        RESTORED,
        "5B7C1A2E-0000-4000-8000-000000000002",
    ]));
    let session = host.open_session("rn").unwrap();
    wait_for_restored(&session, 2).await;
    let (error, _) = failure(&claim(&session, 1).await);
    assert_eq!(error["code"], "bytes.too-large");
    let claimed = ok(&claim(&session, 2).await);
    assert_eq!(
        claimed_ids(&claimed).len(),
        2,
        "the refusal consumed nothing"
    );
}

async fn wait_for_restored(session: &ubm_mobile::MobileSession, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let listed = ok(&call(session, "peers.restored", "{}").await);
        if listed.as_array().unwrap().len() == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "restored peers not listed"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

// -- PR210-53: counters describe the session; process totals are separate ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counters_are_per_session_and_return_to_baseline_independently() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let a = host.open_session("manager-a").unwrap();
    let b = host.open_session("manager-b").unwrap();
    let baseline = counters(&a).await;
    for key in [
        "connectionLeases",
        "scanConsumers",
        "physicalLinks",
        "queuedOperations",
    ] {
        assert_eq!(baseline["counters"][key], 0, "{key}");
    }
    assert_eq!(
        baseline["native"]["liveOps"], 0,
        "the describing call is not counted"
    );
    assert_eq!(baseline["native"]["pendingRadioRequests"], 0);

    // A holds a link and a subscription; B holds a scan.
    connect(&a, "c").await;
    ok(&call(
        &a,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    ok(&call(
        &a,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr", "operationId": "s"})
            .to_string(),
    )
    .await);
    ok(&call(
        &b,
        "scan.start",
        &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "scan"}).to_string(),
    )
    .await);

    let seen_by_a = counters(&a).await;
    assert_eq!(seen_by_a["counters"]["connectionLeases"], 1);
    assert_eq!(seen_by_a["counters"]["physicalLinks"], 1);
    assert_eq!(seen_by_a["counters"]["databaseSnapshots"], 1);
    assert_eq!(seen_by_a["counters"]["subscriptionConsumers"], 1);
    assert_eq!(seen_by_a["counters"]["physicalCccdEnablements"], 1);
    assert_eq!(
        seen_by_a["counters"]["scanConsumers"], 0,
        "B's scan is not A's"
    );
    assert_eq!(seen_by_a["counters"]["activeScanControllers"], 0);
    let seen_by_b = counters(&b).await;
    assert_eq!(seen_by_b["counters"]["scanConsumers"], 1);
    assert_eq!(seen_by_b["counters"]["activeScanControllers"], 1);
    assert_eq!(
        seen_by_b["counters"]["connectionLeases"], 0,
        "A's link is not B's"
    );
    assert_eq!(seen_by_b["counters"]["subscriptionConsumers"], 0);
    // The process totals name the whole owner, explicitly.
    for seen in [&seen_by_a, &seen_by_b] {
        assert_eq!(seen["process"]["counters"]["connectionLeases"], 1);
        assert_eq!(seen["process"]["counters"]["scanConsumers"], 1);
        assert_eq!(seen["process"]["counters"]["subscriptionConsumers"], 1);
    }

    // An operation at the radio counts as dispatched for its own session only.
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::ReadRssi { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let pending = {
        let a = a.clone();
        tokio::spawn(async move {
            call(
                &a,
                "connection.rssi",
                &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "r"}).to_string(),
            )
            .await
        })
    };
    wait_for(|| !radio.held_of(RequestKind::ReadRssi).is_empty()).await;
    let busy_a = counters(&a).await;
    assert_eq!(busy_a["counters"]["dispatchedOperations"], 1);
    assert_eq!(busy_a["native"]["pendingRadioRequests"], 1);
    assert_eq!(busy_a["native"]["liveOps"], 1);
    let busy_b = counters(&b).await;
    assert_eq!(busy_b["counters"]["dispatchedOperations"], 0);
    assert_eq!(busy_b["native"]["pendingRadioRequests"], 0);
    assert_eq!(busy_b["process"]["native"]["pendingRadioRequests"], 1);
    let id = radio.held_of(RequestKind::ReadRssi)[0];
    radio.answer(id, RadioCompletion::Rssi(-60));
    ok(&pending.await.unwrap());

    // A returns to baseline; B's own resources are untouched.
    ok(&call(&a, "session.dispose", "{}").await);
    let disposed_a = counters(&a).await;
    for key in [
        "connectionLeases",
        "physicalLinks",
        "subscriptionConsumers",
        "physicalCccdEnablements",
    ] {
        assert_eq!(
            disposed_a["counters"][key], 0,
            "a disposed session reports baseline: {key}"
        );
    }
    let (refused, _) = failure(&call(&a, "adapter.state", "{}").await);
    assert_eq!(
        refused["code"], "lifecycle.destroyed",
        "only reads of the counters stay open"
    );
    let after_a = counters(&b).await;
    assert_eq!(after_a["counters"]["scanConsumers"], 1);
    assert_eq!(after_a["process"]["counters"]["connectionLeases"], 0);
    assert_eq!(after_a["process"]["counters"]["subscriptionConsumers"], 0);
    ok(&call(
        &b,
        "scan.stop",
        &json!({"operationId": "s2-scan-1"}).to_string(),
    )
    .await);
    let after_b = counters(&b).await;
    for key in [
        "activeScanControllers",
        "scanConsumers",
        "connectionLeases",
        "physicalLinks",
        "subscriptionConsumers",
        "queuedOperations",
        "dispatchedOperations",
        "restorationRecords",
    ] {
        assert_eq!(after_b["counters"][key], 0, "{key}");
    }
    assert_eq!(after_b["native"]["liveOps"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_counts_as_the_claimants_restoration_records() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    host.ingest(restored_ingress(&[RESTORED]));
    let a = host.open_session("manager-a").unwrap();
    let b = host.open_session("manager-b").unwrap();
    wait_for_restored(&a, 1).await;
    ok(&claim(&b, 1023).await);
    assert_eq!(counters(&b).await["counters"]["restorationRecords"], 1);
    let seen_by_a = counters(&a).await;
    assert_eq!(seen_by_a["counters"]["restorationRecords"], 0);
    assert_eq!(seen_by_a["process"]["counters"]["restorationRecords"], 1);
}

// -- PR210-54: preferredPhy at connect -------------------------------------

fn connect_phys(radio: &Scripted) -> Vec<Vec<ubm_mobile::Phy>> {
    radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            ubm_mobile::RadioRequest::Connect { preferred_phy, .. } => Some(preferred_phy.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_connects_with_the_preferred_phys() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    ok(&call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "l", "operationId": "c",
                    "preferredPhy": ["le-2m", "le-1m", "le-2m"]})
        .to_string(),
    )
    .await);
    assert_eq!(
        connect_phys(&radio),
        [vec![ubm_mobile::Phy::Le2m, ubm_mobile::Phy::Le1m]],
        "the radio receives the preference, once per PHY"
    );
    ok(&call(
        &session,
        "connection.disconnect",
        &json!({"peerId": POLAR, "lease": "l"}).to_string(),
    )
    .await);
    connect(&session, "plain").await;
    assert_eq!(connect_phys(&radio)[1], Vec::<ubm_mobile::Phy>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phy_preference_that_cannot_apply_is_refused_before_effects() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let holder = host.open_session("holder").unwrap();
    connect(&holder, "held").await;
    let session = host.open_session("rn").unwrap();
    let before = radio.requests.lock().unwrap().len();
    for (args, code) in [
        // Android ignores the connect PHY with autoConnect.
        (
            json!({"peerId": POLAR, "lease": "l", "operationId": "a",
                   "intent": "when-available", "preferredPhy": ["le-2m"]}),
            "capability.unsupported",
        ),
        // The link is already up: its PHYs were chosen when it was established.
        (
            json!({"peerId": POLAR, "lease": "l", "operationId": "b", "preferredPhy": ["le-coded"]}),
            "capability.unsupported",
        ),
        (
            json!({"peerId": POLAR, "lease": "l", "operationId": "c", "preferredPhy": ["le-3m"]}),
            "argument.invalid",
        ),
    ] {
        let (error, _) = failure(&call(&session, "connection.connect", &args.to_string()).await);
        assert_eq!(error["code"], code, "{args}");
    }
    assert_eq!(radio.requests.lock().unwrap().len(), before, "no effect");
    assert_eq!(counters(&session).await["counters"]["connectionLeases"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_refuses_a_phy_preference_before_effects() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    let before = radio.requests.lock().unwrap().len();
    let (error, _) = failure(
        &call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "l", "operationId": "c", "preferredPhy": ["le-1m"]})
                .to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "capability.unsupported");
    assert_eq!(error["operation"], "connection.connect.preferred-phy");
    assert_eq!(radio.requests.lock().unwrap().len(), before);
}

// -- PR210-69: advertisement appearance and raw record reach JS -------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advertisement_appearance_and_raw_record_travel_with_their_advertisement() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    ok(&call(
        &session,
        "scan.start",
        &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s"}).to_string(),
    )
    .await);
    host.ingest(RadioIngress::Advertisement(Advertisement {
        capture_timestamp_ms: None,
        cached_name: None,
        appearance: Some(0x0341),
        raw_record: Some(vec![0x02, 0x01, 0x06]),
        ..match polar_advertisement() {
            RadioIngress::Advertisement(advertisement) => advertisement,
            _ => unreachable!(),
        }
    }));
    host.ingest(polar_advertisement());
    let records = drain_until(&session, |r| of_type(r, "adv").len() == 2).await;
    let adv = of_type(&records, "adv");
    assert_eq!(adv[0]["appearance"], 0x0341);
    assert_eq!(adv[0]["rawRecordB64"], "AgEG");
    assert_eq!(adv[1]["appearance"], Value::Null, "not reported stays null");
    assert_eq!(adv[1]["rawRecordB64"], Value::Null);
}

// -- 80/81 (N1): writes are bounded by the platform's per-mode answer -------

fn writable_responder(
    limits: Option<ubm_desktop::WriteLimits>,
) -> Box<dyn FnMut(&ubm_mobile::RadioRequest) -> Reply + Send> {
    Box::new(move |request| match request {
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            let properties = &mut services[0].characteristics[0].properties;
            properties.write = true;
            properties.write_without_response = true;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        // No MTU exchange has been reported: the MTU readout is unmeasured.
        ubm_mobile::RadioRequest::ReadMtu { .. } => Reply::Now(RadioCompletion::Mtu(None)),
        ubm_mobile::RadioRequest::ReadWriteLimits { .. } => Reply::Now(match limits {
            Some(limits) => RadioCompletion::WriteLimits(limits),
            None => RadioCompletion::Failed(PlatformFailure::not_dispatched(
                FailureKind::NotConnected,
                "peer is not connected",
            )),
        }),
        other => polar_responder(other),
    })
}

async fn write_bytes(
    session: &ubm_mobile::MobileSession,
    len: usize,
    mode: &str,
    id: &str,
) -> String {
    call(
        session,
        "gatt.write",
        &json!({"peerId": POLAR, "selector": selector(),
                    "valueB64": ubm_mobile::wire::encode_base64(&vec![0x5a; len]),
                    "mode": mode, "operationId": id})
        .to_string(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_writes_before_any_mtu_exchange_with_long_writes_with_response() {
    // Android before `onMtuChanged`: ATT default MTU 23 bounds a command;
    // the stack performs a long write for a request (up to 512 bytes).
    let radio = Scripted::new(writable_responder(Some(ubm_desktop::WriteLimits {
        with_response: 512,
        without_response: 20,
    })));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Android).await;

    let confirmed = ok(&write_bytes(&session, 512, "with-response", "w1").await);
    assert_eq!(confirmed["commitState"], "confirmed");
    let (error, commit) = failure(&write_bytes(&session, 513, "with-response", "w0").await);
    assert_eq!(
        error["code"], "bytes.too-large",
        "no attribute value exceeds 512 bytes"
    );
    assert_eq!(commit, "not-dispatched");
    let short = ok(&write_bytes(&session, 20, "without-response", "w2").await);
    assert_eq!(short["commitState"], "unknown");

    let writes = radio.count(RequestKind::Write);
    let (error, commit) = failure(&write_bytes(&session, 21, "without-response", "w3").await);
    assert_eq!(
        error["code"], "bytes.too-large",
        "a command never exceeds one ATT payload"
    );
    assert_eq!(commit, "not-dispatched");
    assert_eq!(
        radio.count(RequestKind::Write),
        writes,
        "refused before the radio"
    );
    assert_eq!(
        radio.count(RequestKind::ReadMtu),
        0,
        "limits are read per mode, not guessed from the MTU"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_bounds_each_write_mode_by_corebluetooth_maximum_write_value_length() {
    let radio = Scripted::new(writable_responder(Some(ubm_desktop::WriteLimits {
        with_response: 512,
        without_response: 182,
    })));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Apple).await;

    ok(&write_bytes(&session, 512, "with-response", "w1").await);
    ok(&write_bytes(&session, 182, "without-response", "w2").await);
    let (error, commit) = failure(&write_bytes(&session, 183, "without-response", "w3").await);
    assert_eq!(error["code"], "bytes.too-large");
    assert_eq!(commit, "not-dispatched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withheld_write_limit_fails_closed_before_the_radio() {
    let radio = Scripted::new(writable_responder(None));
    let (_host, session) = discovered_session(&radio, MobilePlatform::Android).await;
    let (error, commit) = failure(&write_bytes(&session, 1, "with-response", "w1").await);
    assert_eq!(error["code"], "capability.unavailable");
    assert_eq!(commit, "not-dispatched");
    assert_eq!(radio.count(RequestKind::Write), 0);
}

// -- gatt:maximum-write-length: the platform's own per-mode answer -----------

async fn maximum_write_length(
    session: &ubm_mobile::MobileSession,
    lease: &str,
    mode: &str,
    id: &str,
) -> String {
    call(
        session,
        "connection.maximum-write-length",
        &json!({"peerId": POLAR, "lease": lease, "mode": mode, "operationId": id}).to_string(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_maximum_write_length_before_and_after_an_mtu_exchange() {
    // Before `onMtuChanged` the adapter answers the ATT default MTU 23 for a
    // command; with response the stack performs the long write up to the
    // ATT maximum attribute value (512).
    let limits = std::sync::Arc::new(std::sync::Mutex::new(ubm_desktop::WriteLimits {
        with_response: 512,
        without_response: 20,
    }));
    let answered = limits.clone();
    let radio = Scripted::new(Box::new(move |request| match request {
        ubm_mobile::RadioRequest::ReadWriteLimits { .. } => {
            Reply::Now(RadioCompletion::WriteLimits(*answered.lock().unwrap()))
        }
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;

    let before = ok(&maximum_write_length(&session, "lease-1", "with-response", "m1").await);
    assert_eq!(before, json!({"maximumWriteLength": 512}));
    let before = ok(&maximum_write_length(&session, "lease-1", "without-response", "m2").await);
    assert_eq!(before, json!({"maximumWriteLength": 20}));

    *limits.lock().unwrap() = ubm_desktop::WriteLimits {
        with_response: 512,
        without_response: 229,
    };
    let after = ok(&maximum_write_length(&session, "lease-1", "without-response", "m3").await);
    assert_eq!(after, json!({"maximumWriteLength": 229}));
    assert_eq!(
        radio.count(RequestKind::ReadMtu),
        0,
        "answered from the platform's per-mode limits, never derived from the MTU"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_maximum_write_length_is_corebluetooth_maximum_write_value_length() {
    let radio = Scripted::new(writable_responder(Some(ubm_desktop::WriteLimits {
        with_response: 512,
        without_response: 182,
    })));
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let with = ok(&maximum_write_length(&session, "lease-1", "with-response", "m1").await);
    assert_eq!(with["maximumWriteLength"], 512);
    let without = ok(&maximum_write_length(&session, "lease-1", "without-response", "m2").await);
    assert_eq!(without["maximumWriteLength"], 182);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_effective_mtu_is_unobserved_without_a_radio_read() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let before = radio.count(RequestKind::ReadMtu);
    let answer = ok(&call(
        &session,
        "connection.effective-mtu",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "mtu"}).to_string(),
    )
    .await);
    assert_eq!(answer["mtu"], Value::Null);
    assert_eq!(
        radio.count(RequestKind::ReadMtu),
        before,
        "write length is not an ATT MTU"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maximum_write_length_refusals_are_contract_errors() {
    let radio = Scripted::new(writable_responder(None));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let (error, _) =
        failure(&maximum_write_length(&session, "lease-1", "with-response", "m1").await);
    assert_eq!(
        error["code"], "capability.unavailable",
        "a withheld platform answer is never guessed"
    );
    let (error, _) = failure(&maximum_write_length(&session, "other", "with-response", "m2").await);
    assert_eq!(error["code"], "ownership.denied");
    let (error, _) = failure(&maximum_write_length(&session, "lease-1", "long-write", "m3").await);
    assert_eq!(error["code"], "argument.invalid");
}

// -- 87 (N8): foreground-service leases live as long as their scope ---------

fn leasing_responder() -> Box<dyn FnMut(&ubm_mobile::RadioRequest) -> Reply + Send> {
    let mut next = 0u64;
    Box::new(move |request| match request {
        ubm_mobile::RadioRequest::AcquireBackground { .. } => {
            next += 1;
            Reply::Now(RadioCompletion::Lease(format!("background-{next}")))
        }
        other => polar_responder(other),
    })
}

async fn acquire(session: &ubm_mobile::MobileSession) -> String {
    ok(&call(
        session,
        "background.acquire",
        &json!({"kind": "connected-device", "reason": "workout"}).to_string(),
    )
    .await)["leaseId"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn released_leases(radio: &Scripted) -> Vec<String> {
    radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            ubm_mobile::RadioRequest::ReleaseBackground { lease_id, .. } => Some(lease_id.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scoped_background_lease_outlives_the_manager_that_acquired_it() {
    let radio = Scripted::new(leasing_responder());
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let first = host.open_scoped_session("rn", "module-1").unwrap();
    let lease = acquire(&first).await;
    let disposed = ok(&call(&first, "session.dispose", "{}").await);
    assert_eq!(disposed["state"], "released");
    assert!(
        released_leases(&radio).is_empty(),
        "manager destroy keeps the foreground service"
    );

    // A later manager of the same module updates and releases it.
    let second = host.open_scoped_session("rn", "module-1").unwrap();
    let other = host.open_scoped_session("rn", "module-2").unwrap();
    let (error, _) = failure(
        &call(
            &other,
            "background.release",
            &json!({"leaseId": lease}).to_string(),
        )
        .await,
    );
    assert_eq!(
        error["code"], "ownership.denied",
        "another module never reaches it"
    );
    ok(&call(
        &second,
        "background.update-notification",
        &json!({"leaseId": lease, "title": "Recording"}).to_string(),
    )
    .await);
    let released = ok(&call(
        &second,
        "background.release",
        &json!({"leaseId": lease}).to_string(),
    )
    .await);
    assert_eq!(released["state"], "released");
    assert_eq!(released_leases(&radio), vec![lease]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_scope_releases_exactly_its_leases_and_retries_failures() {
    let radio = Scripted::new(leasing_responder());
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let a = host.open_scoped_session("rn", "module-a").unwrap();
    let b = host.open_scoped_session("rn", "module-b").unwrap();
    let lease_a = acquire(&a).await;
    let lease_b = acquire(&b).await;
    ok(&call(&a, "session.dispose", "{}").await);

    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::ReleaseBackground { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::not_dispatched(FailureKind::Platform, "stopForeground refused"),
        )),
        other => polar_responder(other),
    }));
    let failed = parse(&host.release_background_scope("module-a").await);
    assert_eq!(failed["state"], "release-failed");
    assert_eq!(failed["failures"][0]["resourceKind"], "background");

    radio.set_responder(Box::new(polar_responder));
    let released = parse(&host.release_background_scope("module-a").await);
    assert_eq!(released["state"], "released");
    assert_eq!(released_leases(&radio), vec![lease_a.clone(), lease_a]);
    let again = parse(&host.release_background_scope("module-a").await);
    assert_eq!(again["state"], "released");
    assert_eq!(
        released_leases(&radio).len(),
        2,
        "a released scope holds nothing"
    );

    // module-b's lease is untouched and still releasable by its session.
    let released = ok(&call(
        &b,
        "background.release",
        &json!({"leaseId": lease_b}).to_string(),
    )
    .await);
    assert_eq!(released["state"], "released");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unscoped_session_releases_its_background_at_dispose() {
    let radio = Scripted::new(leasing_responder());
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let lease = acquire(&session).await;
    let disposed = ok(&call(&session, "session.dispose", "{}").await);
    assert_eq!(disposed["state"], "released");
    assert_eq!(released_leases(&radio), vec![lease]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_shutdown_releases_every_scoped_background_lease() {
    let radio = Scripted::new(leasing_responder());
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_scoped_session("rn", "module-1").unwrap();
    let lease = acquire(&session).await;
    ok(&call(&session, "session.dispose", "{}").await);
    let record = parse(&host.shutdown().await);
    assert_eq!(record["state"], "released", "{record}");
    assert_eq!(released_leases(&radio), vec![lease]);
}

/// Finding 95: a discovery the core refuses whole crosses the mobile wire
/// with its typed identity unchanged — a malformed platform UUID is
/// `protocol.malformed`, a database past the ATT handle space
/// `capability.limited` — and nothing is skipped or partially current.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_discovery_crosses_the_wire_whole_and_typed() {
    let cases: Vec<(Vec<ubm_desktop::ServiceSnapshot>, &str, &str)> = vec![
        (
            {
                let mut services = polar_services();
                services[0].characteristics[0].uuid = "not-a-uuid".to_owned();
                services
            },
            "protocol.malformed",
            "discovery.snapshot.uuid",
        ),
        (
            {
                let mut services = polar_services();
                let template = services[0].characteristics[0].clone();
                services[0].characteristics = (0..65_535u32)
                    .map(|index| ubm_desktop::CharacteristicSnapshot {
                        uuid: format!("{:08x}-0000-1000-8000-00805f9b34fb", 0x10_0000 + index),
                        descriptors: Vec::new(),
                        ..template.clone()
                    })
                    .collect();
                services
            },
            "capability.limited",
            "discovery.database-bound",
        ),
    ];
    for (services, code, operation) in cases {
        let radio = Scripted::new(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::Discover { .. } => {
                Reply::Now(RadioCompletion::Discovered(services.clone()))
            }
            other => polar_responder(other),
        }));
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        connect(&session, "c").await;
        let answer = call(
            &session,
            "gatt.discover",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
        )
        .await;
        let (error, _) = failure(&answer);
        assert_eq!(error["code"], code, "{answer}");
        assert_eq!(error["operation"], operation, "{answer}");
        assert!(!answer.contains("skipped"), "{answer}");
    }
}

// -- 104/105: every lost control record has an owner re-read ---------------

async fn reconcile(session: &ubm_mobile::MobileSession) -> Value {
    ok(&call(session, "session.reconcile", "{}").await)
}

fn link_of<'a>(snapshot: &'a Value, generation: &Value) -> &'a Value {
    snapshot["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|link| link["connectionGeneration"] == *generation)
        .unwrap_or_else(|| panic!("no link {generation} in {snapshot}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_answers_every_fact_a_lost_control_record_carried() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let first = connect(&session, "c1").await;
    let discovered = ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
    )
    .await);
    ok(&subscribe_with(&session, "prefer-notification", "s1").await);

    let snapshot = reconcile(&session).await;
    assert_eq!(snapshot["adapter"]["power"], "on");
    assert_eq!(snapshot["scan"], Value::Null);
    assert_eq!(snapshot["restored"], json!([]));
    let live = link_of(&snapshot, &first["connectionGeneration"]);
    assert_eq!(live["peerId"], POLAR);
    assert_eq!(live["state"], "connected");
    assert_eq!(live["reason"], Value::Null);
    assert_eq!(live["databaseGeneration"], discovered["databaseGeneration"]);
    assert_eq!(live["databaseChange"], Value::Null);
    assert_eq!(
        snapshot["subscriptions"],
        json!([{"consumer": "s1", "state": "live"}])
    );

    // db-changed: the same facts the record carried.
    host.ingest(RadioIngress::ServicesChanged {
        peer_id: POLAR.to_owned(),
    });
    let records = drain_until(&session, |r| {
        !of_type(r, "db-changed").is_empty() && !of_type(r, "stream-end").is_empty()
    })
    .await;
    let changed = of_type(&records, "db-changed")[0].clone();
    let ended = of_type(&records, "stream-end")[0].clone();
    let snapshot = reconcile(&session).await;
    let link = link_of(&snapshot, &first["connectionGeneration"]);
    assert_eq!(link["state"], "connected");
    assert_eq!(
        link["databaseGeneration"],
        Value::Null,
        "undiscovered since the change"
    );
    assert_eq!(link["databaseChange"], changed["databaseGeneration"]);
    assert_eq!(
        link["databaseState"], "undiscovered",
        "the core dropped the changed database"
    );
    assert_eq!(
        snapshot["subscriptions"],
        json!([{"consumer": "s1", "state": "ended", "reason": ended["reason"],
                "droppedItems": ended["droppedItems"], "droppedBytes": ended["droppedBytes"]}])
    );

    // security: the platform's last report.
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => {
            Reply::Now(RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Unauthenticated,
                secure_connections: ubm_mobile::SecureConnectionsState::Yes,
                pairing_possible: None,
            }))
        }
        other => polar_responder(other),
    }));
    let security = ok(&call(
        &session,
        "security.state",
        &json!({"peerId": POLAR, "operationId": "security-state"}).to_string(),
    )
    .await);
    let snapshot = reconcile(&session).await;
    assert_eq!(
        snapshot["security"],
        json!([{"peerId": POLAR, "state": security}])
    );

    // link loss, then a reconnect under a new generation: both are visible.
    host.ingest(RadioIngress::Connection {
        peer_id: POLAR.to_owned(),
        connected: false,
        status: Some(8),
    });
    let records = drain_until(&session, |r| !of_type(r, "link").is_empty()).await;
    let lost = of_type(&records, "link")[0].clone();
    let snapshot = reconcile(&session).await;
    let ended_link = link_of(&snapshot, &first["connectionGeneration"]);
    assert_eq!(ended_link["state"], "ended");
    assert_eq!(ended_link["reason"], lost["reason"]);
    assert_eq!(ended_link["databaseGeneration"], lost["databaseGeneration"]);

    ok(&call(
        &session,
        "connection.disconnect",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "x"}).to_string(),
    )
    .await);
    let second = connect(&session, "c2").await;
    assert_ne!(
        second["connectionGeneration"],
        first["connectionGeneration"]
    );
    let snapshot = reconcile(&session).await;
    assert_eq!(
        link_of(&snapshot, &second["connectionGeneration"])["state"],
        "connected"
    );
    assert_eq!(
        link_of(&snapshot, &first["connectionGeneration"])["state"],
        "ended"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_connection_callback_preserves_replacement_generation() {
    async fn replacement(
        host: &std::sync::Arc<ubm_mobile::MobileHost>,
        session: &ubm_mobile::MobileSession,
        prefix: &str,
    ) -> (Value, Value) {
        let first = connect(session, &format!("{prefix}-a")).await;
        host.ingest(RadioIngress::Connection {
            peer_id: POLAR.to_owned(),
            connected: false,
            status: Some(8),
        });
        // A link-loss lifecycle emits both its link record and the
        // generation-scoped security reset. Drain the complete lifecycle
        // transition before installing the replacement generation.
        drain_until(session, |records| {
            !of_type(records, "link").is_empty() && !of_type(records, "security").is_empty()
        })
        .await;
        ok(&call(
            session,
            "connection.disconnect",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": format!("{prefix}-release")})
                .to_string(),
        )
        .await);
        let second = connect(session, &format!("{prefix}-b")).await;
        (first, second)
    }

    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("scoped").expect("session");
    let (first, second) = replacement(&host, &session, "scoped").await;
    radio.set_responder(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => {
            Reply::Now(RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Authenticated,
                secure_connections: ubm_mobile::SecureConnectionsState::Yes,
                pairing_possible: Some(true),
            }))
        }
        other => polar_responder(other),
    }));
    ok(&call(
        &session,
        "security.state",
        &json!({"peerId": POLAR, "operationId": "scoped-security"}).to_string(),
    )
    .await);
    host.ingest(RadioIngress::ConnectionScoped {
        peer_id: POLAR.to_owned(),
        expected_generation: first["connectionGeneration"]
            .as_str()
            .expect("first generation")
            .to_owned(),
        connected: false,
        status: Some(8),
    });
    let snapshot = reconcile(&session).await;
    assert_eq!(
        link_of(&snapshot, &second["connectionGeneration"])["state"],
        "connected",
        "a stale scoped loss must preserve B"
    );
    assert_eq!(
        snapshot["security"][0]["state"],
        json!({
            "bond": "bonded",
            "encryption": "encrypted",
            "authentication": "authenticated",
            "secureConnections": "yes",
            "pairingPossible": true
        }),
        "stale A must not reset B's security entry"
    );
    host.ingest(RadioIngress::ConnectionScoped {
        peer_id: POLAR.to_owned(),
        expected_generation: second["connectionGeneration"]
            .as_str()
            .expect("second generation")
            .to_owned(),
        connected: false,
        status: Some(8),
    });
    let records = drain_until(&session, |records| !of_type(records, "link").is_empty()).await;
    assert_eq!(of_type(&records, "link").len(), 1);
    let security_records = of_type(&records, "security");
    assert_eq!(
        security_records.len(),
        1,
        "B loss emits one security update"
    );
    assert_eq!(
        security_records[0]["state"],
        json!({
            "bond": "bonded",
            "encryption": "unknown",
            "authentication": "unknown",
            "secureConnections": "unknown",
            "pairingPossible": true
        })
    );
    assert_eq!(
        link_of(&reconcile(&session).await, &second["connectionGeneration"])["state"],
        "ended"
    );
    host.shutdown().await;

    // Counterfactual: the legacy peer-only ingress has no generation fence and
    // therefore mutates B, proving the scoped assertion above is meaningful.
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("unscoped").expect("session");
    let (first, second) = replacement(&host, &session, "unscoped").await;
    host.ingest(RadioIngress::Connection {
        peer_id: POLAR.to_owned(),
        connected: false,
        status: Some(8),
    });
    let records = drain_until(&session, |records| !of_type(records, "link").is_empty()).await;
    assert_eq!(of_type(&records, "link").len(), 1);
    let snapshot = reconcile(&session).await;
    assert_eq!(
        link_of(&snapshot, &second["connectionGeneration"])["state"],
        "ended",
        "peer-only loss is the mutation counterfactual"
    );
    assert_ne!(
        first["connectionGeneration"],
        second["connectionGeneration"]
    );
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_answers_the_restored_set_and_the_scan_membership() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    host.ingest(restored_ingress(&[RESTORED]));
    drain_until(&session, |r| !of_type(r, "restored").is_empty()).await;
    let scan = ok(&call(
        &session,
        "scan.start",
        &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s"}).to_string(),
    )
    .await);
    let snapshot = reconcile(&session).await;
    assert_eq!(
        snapshot["restored"],
        json!([{"peerId": RESTORED, "name": "Polar H10", "connected": true}])
    );
    assert_eq!(snapshot["scan"], scan["operationId"]);
    host.ingest(RadioIngress::ScanFailed {
        detail: "stopped".to_owned(),
    });
    drain_until(&session, |r| !of_type(r, "scan-end").is_empty()).await;
    assert_eq!(reconcile(&session).await["scan"], Value::Null);
}

// -- 109: op.cancel is classified exactly by admission ------------------------

fn bonded_radio() -> std::sync::Arc<Scripted> {
    Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::BondedPeers { .. } => {
            Reply::Now(RadioCompletion::BondedPeers(Vec::new()))
        }
        other => polar_responder(other),
    }))
}

fn cancel_args(id: &str, admission: u64) -> String {
    json!({"operationId": id, "admission": admission}).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_cancel_after_thousands_of_finished_operations_is_already_terminal() {
    let radio = bonded_radio();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    for admission in 1..=5_001u64 {
        ok(&session
            .call(
                "peers.bonded",
                &json!({"operationId": format!("b{admission}"), "admission": admission})
                    .to_string(),
            )
            .await);
    }
    let ack = ok(&session.call("op.cancel", &cancel_args("b1", 1)).await);
    assert_eq!(ack["state"], "already-terminal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_early_cancel_survives_thousands_of_other_early_cancels() {
    let radio = bonded_radio();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let ack = ok(&session.call("op.cancel", &cancel_args("early", 1)).await);
    assert_eq!(ack["state"], "cancellation-requested");
    for admission in 2..=5_002u64 {
        ok(&session
            .call(
                "op.cancel",
                &cancel_args(&format!("t{admission}"), admission),
            )
            .await);
    }
    let before = radio.count(RequestKind::BondedPeers);
    let (error, _) = failure(
        &session
            .call(
                "peers.bonded",
                &json!({"operationId": "early", "admission": 1}).to_string(),
            )
            .await,
    );
    assert_eq!(error["code"], "operation.aborted");
    assert_eq!(
        radio.count(RequestKind::BondedPeers),
        before,
        "zero effects"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admissions_are_strictly_increasing_and_bound_to_their_operation() {
    let radio = bonded_radio();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let bonded =
        |id: &str, admission: u64| json!({"operationId": id, "admission": admission}).to_string();
    ok(&session.call("peers.bonded", &bonded("a", 5)).await);
    for (id, admission) in [("b", 5), ("c", 4)] {
        let (error, _) = failure(&session.call("peers.bonded", &bonded(id, admission)).await);
        assert_eq!(error["code"], "argument.invalid", "{id}");
        assert_eq!(error["operation"], "ubm-mobile.wire.args.admission");
    }
    // An operation id without an admission (and the reverse) is refused.
    let (error, _) = failure(
        &session
            .call("peers.bonded", &json!({"operationId": "d"}).to_string())
            .await,
    );
    assert_eq!(error["code"], "argument.invalid");
    let (error, _) = failure(
        &session
            .call("adapter.state", &json!({"admission": 9}).to_string())
            .await,
    );
    assert_eq!(error["code"], "argument.invalid");
    // A pre-admission cancel beyond the window is a protocol violation.
    let (error, _) = failure(
        &session
            .call(
                "op.cancel",
                &cancel_args("far", 10 + ubm_mobile::session::ADMISSION_WINDOW + 1),
            )
            .await,
    );
    assert_eq!(error["code"], "argument.invalid");
}

// -- 112 (B1): a connect without a budget waits as long as legacy did --------

fn holding_connects() -> std::sync::Arc<Scripted> {
    Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Connect { .. } => Reply::Hold,
        other => polar_responder(other),
    }))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_connect_without_a_budget_waits_past_any_backstop_until_cancelled() {
    for intent in ["direct", "when-available"] {
        let radio = holding_connects();
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let pending = tokio::spawn({
            let session = session.clone();
            let args = json!({"peerId": POLAR, "lease": "l", "intent": intent, "operationId": "c"})
                .to_string();
            async move { call(&session, "connection.connect", &args).await }
        });
        tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        assert!(
            !pending.is_finished(),
            "{intent}: legacy waited indefinitely"
        );
        assert_eq!(radio.count(RequestKind::Connect), 1);
        ok(&call(
            &session,
            "op.cancel",
            &json!({"operationId": "c"}).to_string(),
        )
        .await);
        let (error, _) = failure(&pending.await.unwrap());
        assert_eq!(error["code"], "operation.aborted", "{intent}");
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_connect_with_a_budget_ends_at_that_budget() {
    let radio = holding_connects();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let started = tokio::time::Instant::now();
    let text = call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "l", "operationId": "c", "budgetMs": 500_000})
            .to_string(),
    )
    .await;
    let envelope = parse(&text);
    assert_eq!(envelope["ok"], false);
    // Finding 161: the deadline expired before any link came up — the peer
    // did not answer — so the budgeted connect reports `connection.failed`
    // (caller-decides) with the deadline fact, on every host.
    let (error, _) = failure(&text);
    assert_eq!(error["code"], "connection.failed");
    assert_eq!(envelope["retryability"], "caller-decides");
    assert_eq!(error["platform"]["domain"], "core");
    assert_eq!(error["platform"]["code"], "deadline-expired");
    assert_eq!(started.elapsed(), Duration::from_millis(500_000));
}

// -- 113 (B2): radio failures carry legacy React Native's error identity -----

fn failing(
    platform_failure: PlatformFailure,
) -> Box<dyn FnMut(&ubm_mobile::RadioRequest) -> Reply + Send> {
    Box::new(move |request| match request {
        ubm_mobile::RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            let properties = &mut services[0].characteristics[0].properties;
            properties.read = true;
            properties.write = true;
            Reply::Now(RadioCompletion::Discovered(services))
        }
        ubm_mobile::RadioRequest::Read { .. } | ubm_mobile::RadioRequest::Write { .. } => {
            Reply::Now(RadioCompletion::Failed(platform_failure.clone()))
        }
        other => polar_responder(other),
    })
}

async fn failed_op(platform: MobilePlatform, failure_value: PlatformFailure, op: &str) -> Value {
    let radio = Scripted::new(failing(failure_value));
    let (_host, session) = discovered_session(&radio, platform).await;
    let args = if op == "gatt.write" {
        json!({"peerId": POLAR, "selector": selector(), "valueB64": "AQ==",
               "mode": "with-response", "operationId": "w"})
    } else {
        json!({"peerId": POLAR, "selector": selector(), "operationId": "r"})
    };
    parse(&call(&session, op, &args.to_string()).await)
}

fn gatt_failure(status: i32) -> PlatformFailure {
    PlatformFailure {
        gatt_status: Some(status),
        ..PlatformFailure::new(FailureKind::GattStatus, "GATT_INSUFFICIENT_AUTHENTICATION")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_android_gatt_failure_is_platform_failure_with_the_android_status() {
    let refused = PlatformFailure {
        gatt_status: Some(3),
        ..PlatformFailure::new(FailureKind::GattStatus, "GATT_WRITE_NOT_PERMITTED")
    };
    let envelope = failed_op(MobilePlatform::Android, refused, "gatt.write").await;
    assert_eq!(envelope["error"]["code"], "platform.failure");
    assert_eq!(envelope["error"]["domain"], "platform");
    assert_eq!(
        envelope["error"]["platform"],
        json!({"domain": "android", "code": "writeFailed",
               "message": "GATT_WRITE_NOT_PERMITTED",
               "metadata": {"androidGattStatus": 3}})
    );
    assert_eq!(envelope["commit"], "uncertain");
}

/// Owner decision (5.0): a refusal for lack of authentication, authorization
/// or encryption is `platform.security` (recovery: pair) on every host that
/// can tell, the platform's answer kept — Android GATT 5/8/12/15/137 and
/// Apple `CBATTErrorDomain` 5/8/12/15 alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_security_refusal_is_platform_security_on_both_platforms() {
    for status in [5, 8, 12, 15, 137] {
        let read = failed_op(MobilePlatform::Android, gatt_failure(status), "gatt.read").await;
        assert_eq!(
            read["error"]["code"], "platform.security",
            "android {status}"
        );
        assert_eq!(read["error"]["platform"]["code"], "readFailed");
        assert_eq!(
            read["error"]["platform"]["metadata"]["androidGattStatus"],
            status
        );
    }
    let write = failed_op(MobilePlatform::Android, gatt_failure(5), "gatt.write").await;
    assert_eq!(write["error"]["code"], "platform.security");
    assert_eq!(
        write["commit"], "uncertain",
        "a dispatched write stays uncertain"
    );
    assert_eq!(write["retryability"], "never");
    for code in [5, 15] {
        let att = PlatformFailure {
            gatt_status: Some(code),
            native_domain: Some("CBATTErrorDomain".to_owned()),
            native_code: Some(i64::from(code)),
            ..PlatformFailure::new(FailureKind::GattStatus, "Authentication is insufficient.")
        };
        let read = failed_op(MobilePlatform::Apple, att, "gatt.read").await;
        assert_eq!(read["error"]["code"], "platform.security", "apple {code}");
        assert_eq!(read["error"]["platform"]["domain"], "CBATTErrorDomain");
        assert_eq!(read["error"]["platform"]["code"], code.to_string());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_android_link_loss_is_connection_lost_as_legacy_reported_it() {
    for failure_value in [
        gatt_failure(19),
        PlatformFailure::new(FailureKind::NotConnected, "link lost"),
    ] {
        let envelope = failed_op(MobilePlatform::Android, failure_value, "gatt.read").await;
        assert_eq!(envelope["error"]["code"], "connection.lost");
        assert_eq!(envelope["error"]["domain"], "connection");
        assert_eq!(envelope["error"]["platform"]["domain"], "android");
        assert_eq!(envelope["error"]["platform"]["code"], "connectionLost");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apple_failure_carries_the_nserror_domain_and_code() {
    let att = PlatformFailure {
        gatt_status: Some(3),
        native_domain: Some("CBATTErrorDomain".to_owned()),
        native_code: Some(3),
        ..PlatformFailure::new(FailureKind::GattStatus, "Writing is not permitted.")
    };
    let envelope = failed_op(MobilePlatform::Apple, att, "gatt.write").await;
    assert_eq!(envelope["error"]["code"], "platform.failure");
    assert_eq!(
        envelope["error"]["platform"],
        json!({"domain": "CBATTErrorDomain", "code": "3",
               "message": "Writing is not permitted.", "metadata": {}})
    );
    // Without an NSError the legacy native code names the verb.
    let bare = PlatformFailure::new(FailureKind::Platform, "no write limit");
    let envelope = failed_op(MobilePlatform::Apple, bare, "gatt.read").await;
    assert_eq!(envelope["error"]["platform"]["domain"], "corebluetooth");
    assert_eq!(envelope["error"]["platform"]["code"], "readFailed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_cancel_is_operation_aborted_without_platform_detail() {
    let envelope = failed_op(
        MobilePlatform::Android,
        PlatformFailure::new(FailureKind::Cancelled, "cancelled"),
        "gatt.read",
    )
    .await;
    assert_eq!(envelope["error"]["code"], "operation.aborted");
    assert_eq!(envelope["error"]["platform"], Value::Null);
}

/// Ported from 4.x `react-native-android-vertical-slice.test.js` ("Android
/// normalizes the native CCCD link-loss terminal…", "Android keeps ordinary
/// CCCD status failures as platform failures").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_cccd_failures_keep_their_legacy_identity() {
    for (status, code, native_code) in [
        (19, "connection.lost", "connectionLost"),
        (133, "platform.failure", "subscriptionFailed"),
    ] {
        let radio = Scripted::new(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::EnableNotifications { .. } => {
                Reply::Now(RadioCompletion::Failed(gatt_failure(status)))
            }
            other => polar_responder(other),
        }));
        let (_host, session) = discovered_session(&radio, MobilePlatform::Android).await;
        let (error, _) = failure(&subscribe_with(&session, "prefer-notification", "s").await);
        assert_eq!(error["code"], code, "status {status}");
        assert_eq!(error["platform"]["domain"], "android");
        assert_eq!(error["platform"]["code"], native_code);
        assert_eq!(error["platform"]["metadata"]["androidGattStatus"], status);
    }
}

// -- 123 (S4): user- and OS-driven waits have no backstop -------------------

fn holding_user_waits() -> std::sync::Arc<Scripted> {
    Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => {
            Reply::Now(RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::NotBonded,
                encryption: ubm_mobile::EncryptionState::Unknown,
                authentication: ubm_mobile::AuthenticationState::Unknown,
                secure_connections: ubm_mobile::SecureConnectionsState::Unknown,
                pairing_possible: Some(true),
            }))
        }
        ubm_mobile::RadioRequest::CreateBond { .. }
        | ubm_mobile::RadioRequest::CancelBond { .. }
        | ubm_mobile::RadioRequest::AssociateCompanion { .. } => Reply::Hold,
        other => polar_responder(other),
    }))
}

fn user_wait(op: &str, budget: Option<u64>) -> String {
    let mut args = match op {
        "security.pair" => json!({"peerId": POLAR, "transport": "auto", "operationId": "u"}),
        "security.cancel-pairing" => json!({"peerId": POLAR, "operationId": "u"}),
        _ => json!({"name": "Polar", "operationId": "u"}),
    };
    if let Some(budget) = budget {
        args["budgetMs"] = json!(budget);
    }
    args.to_string()
}

const USER_WAITS: [&str; 3] = [
    "security.pair",
    "security.cancel-pairing",
    "companion.associate",
];

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_user_or_os_wait_without_a_budget_waits_past_any_backstop_until_cancelled() {
    for op in USER_WAITS {
        let radio = holding_user_waits();
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let pending = tokio::spawn({
            let session = session.clone();
            let args = user_wait(op, None);
            async move { call(&session, op, &args).await }
        });
        tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        assert!(
            !pending.is_finished(),
            "{op}: legacy waited for the OS/user"
        );
        ok(&call(
            &session,
            "op.cancel",
            &json!({"operationId": "u"}).to_string(),
        )
        .await);
        let (error, _) = failure(&pending.await.unwrap());
        assert_eq!(error["code"], "operation.aborted", "{op}");
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_user_or_os_wait_with_a_budget_ends_at_that_budget() {
    for op in USER_WAITS {
        let radio = holding_user_waits();
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let started = tokio::time::Instant::now();
        let (error, _) = failure(&call(&session, op, &user_wait(op, Some(300_000))).await);
        assert_eq!(error["code"], "operation.timed-out", "{op}");
        assert_eq!(started.elapsed(), Duration::from_millis(300_000), "{op}");
    }
}

/// Every platform reports one word for one fact (owner decision, 5.0,
/// superseding finding 132's Apple identity rule): an operation pending at a
/// disconnect on Apple fails `connection.lost`, as on Android, with the
/// NSError the platform failed it with (owned radio 1016/1020, CoreBluetooth
/// `peripheralDisconnected` 7) kept as the platform detail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apple_operation_pending_at_a_disconnect_is_connection_lost_with_its_nserror() {
    for (domain, code, op) in [
        (
            "com.sfourdrinier.unifiedblemanager.corebluetooth",
            1020,
            "gatt.read",
        ),
        (
            "com.sfourdrinier.unifiedblemanager.corebluetooth",
            1016,
            "gatt.discover",
        ),
        ("CBErrorDomain", 7, "gatt.discover"),
    ] {
        let disconnected = PlatformFailure {
            native_domain: Some(domain.to_owned()),
            native_code: Some(code),
            ..PlatformFailure::new(FailureKind::NotConnected, "CoreBluetooth disconnected")
        };
        let envelope = if op == "gatt.discover" {
            let radio = Scripted::new(Box::new(move |request| match request {
                ubm_mobile::RadioRequest::Discover { .. } => {
                    Reply::Now(RadioCompletion::Failed(disconnected.clone()))
                }
                other => polar_responder(other),
            }));
            let (host, _) = open(&radio, MobilePlatform::Apple).await;
            let session = host.open_session("rn").unwrap();
            connect(&session, "c").await;
            parse(
                &call(
                    &session,
                    "gatt.discover",
                    &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
                )
                .await,
            )
        } else {
            failed_op(MobilePlatform::Apple, disconnected, op).await
        };
        assert_eq!(
            envelope["error"]["code"], "connection.lost",
            "{domain}#{code} {op}"
        );
        assert_eq!(envelope["error"]["domain"], "connection");
        assert_eq!(envelope["error"]["platform"]["domain"], domain);
        assert_eq!(envelope["error"]["platform"]["code"], code.to_string());
    }
}

// -- 133: a named Android native code travels to the Expo layer -------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_android_native_code_names_the_platform_detail_whatever_the_kind() {
    for (kind, code) in [
        (FailureKind::Unsupported, "capability.unsupported"),
        (FailureKind::PermissionDenied, "permission.denied"),
        (FailureKind::Platform, "platform.failure"),
    ] {
        let named = PlatformFailure {
            native_name: Some("foregroundServiceNotConfigured".to_owned()),
            ..PlatformFailure::new(kind, "Rebuild with configured notification metadata.")
        };
        let radio = Scripted::new(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::AcquireBackground { .. } => {
                Reply::Now(RadioCompletion::Failed(named.clone()))
            }
            other => polar_responder(other),
        }));
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let (error, _) = failure(
            &call(
                &session,
                "background.acquire",
                &json!({"kind": "connected-device", "reason": "workout"}).to_string(),
            )
            .await,
        );
        assert_eq!(error["code"], code);
        assert_eq!(
            error["platform"],
            json!({"domain": "android", "code": "foregroundServiceNotConfigured",
                   "message": "Rebuild with configured notification metadata.", "metadata": {}})
        );
    }
}

// -- 139 (AN-1..3): Android link-control and scan-option identities --------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_scan_phy_and_report_delay_reach_the_radio() {
    for phy in ["all-supported", "1m", "coded"] {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let platform =
            json!({"mode": "balanced", "legacy": false, "phy": phy, "reportDelayMs": 500});
        ok(
            &call(
                &session,
                "scan.start",
                &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s", "platform": platform})
                    .to_string(),
            )
            .await,
        );
        let requests = radio.requests.lock().unwrap();
        let scan = requests
            .iter()
            .find_map(|request| match request {
                ubm_mobile::RadioRequest::StartScan { scan, .. } => Some(scan),
                _ => None,
            })
            .expect("the supported scan reaches the actual radio adapter boundary");
        let android = scan.android.as_ref().unwrap();
        assert_eq!(android.report_delay_ms, Some(500));
        assert_eq!(android.phy.map(|value| value.as_str()), Some(phy));
        assert_eq!(android.legacy, Some(false));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_android_batching_and_phy_options_never_reach_the_radio() {
    for platform in [
        json!({"reportDelayMs": -1}),
        json!({"reportDelayMs": 2_147_483_648_u64}),
        json!({"reportDelayMs": 0.5}),
        json!({"phy": "le-coded"}),
        json!({"phy": "2m"}),
    ] {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("rn").unwrap();
        let (error, _) = failure(&call(&session, "scan.start",
            &json!({"serviceUuids": [], "duplicatePolicy": "all", "operationId": "s", "platform": platform}).to_string()).await);
        assert_eq!(error["code"], "argument.invalid");
        assert_eq!(radio.count(RequestKind::StartScan), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_phy_request_is_argument_invalid_in_the_connection_domain_as_legacy() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let (error, _) = failure(
        &call(
            &session,
            "connection.request-phy",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "p"}).to_string(),
        )
        .await,
    );
    assert_eq!(error["code"], "argument.invalid");
    assert_eq!(error["domain"], "connection");
    assert_eq!(radio.count(RequestKind::RequestPhy), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mtu_below_23_reaches_the_radio_as_legacy_did() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::RequestMtu { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::new(FailureKind::Platform, "requestMtu failed to start"),
        )),
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c").await;
    let (error, _) = failure(
        &call(
            &session,
            "connection.request-mtu",
            &json!({"peerId": POLAR, "lease": "lease-1", "mtu": 10, "operationId": "m"})
                .to_string(),
        )
        .await,
    );
    let requested = radio
        .requests
        .lock()
        .unwrap()
        .iter()
        .find_map(|request| match request {
            ubm_mobile::RadioRequest::RequestMtu { mtu, .. } => Some(*mtu),
            _ => None,
        });
    assert_eq!(
        requested,
        Some(10),
        "legacy passed the request to the platform"
    );
    assert_eq!(error["code"], "platform.failure");
    assert_eq!(error["platform"]["code"], "requestMtuFailed");
}

/// Owner decision (5.0): a connect whose link the platform could not
/// establish (Android GATT 133 / HCI 0x3E, CoreBluetooth `connectionFailed`)
/// reports `caller-decides` on the wire, with the platform's answer kept;
/// the owner never retries it. A connect refused for another reason, and
/// a dispatched write, stay `never`: every failure envelope says which.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_connect_failure_is_caller_decides_on_the_wire() {
    let cases = [
        (
            MobilePlatform::Android,
            PlatformFailure {
                gatt_status: Some(133),
                ..PlatformFailure::new(
                    FailureKind::GattStatus,
                    "Android GATT connection failed with status 133",
                )
            },
            "caller-decides",
        ),
        (
            MobilePlatform::Android,
            PlatformFailure {
                gatt_status: Some(62),
                ..PlatformFailure::new(
                    FailureKind::GattStatus,
                    "Android GATT connection failed with status 62",
                )
            },
            "caller-decides",
        ),
        (
            MobilePlatform::Android,
            PlatformFailure {
                gatt_status: Some(5),
                ..PlatformFailure::new(FailureKind::GattStatus, "insufficient authentication")
            },
            "never",
        ),
        (
            MobilePlatform::Apple,
            PlatformFailure {
                native_domain: Some("CBErrorDomain".to_owned()),
                native_code: Some(10),
                ..PlatformFailure::new(FailureKind::Platform, "CBErrorDomain#10: Connection failed")
            },
            "caller-decides",
        ),
        (
            MobilePlatform::Apple,
            PlatformFailure {
                native_domain: Some("CBErrorDomain".to_owned()),
                native_code: Some(6),
                ..PlatformFailure::new(
                    FailureKind::Platform,
                    "CBErrorDomain#6: The connection has timed out",
                )
            },
            "caller-decides",
        ),
        (
            MobilePlatform::Apple,
            PlatformFailure {
                native_domain: Some("CBErrorDomain".to_owned()),
                native_code: Some(14),
                ..PlatformFailure::new(
                    FailureKind::Platform,
                    "CBErrorDomain#14: Peer removed pairing information",
                )
            },
            "never",
        ),
    ];
    for (platform, answer, retryability) in cases {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, platform).await;
        let session = host.open_session("rn").unwrap();
        let refusal = answer.clone();
        radio.set_responder(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::Connect { .. } => {
                Reply::Now(RadioCompletion::Failed(refusal.clone()))
            }
            other => polar_responder(other),
        }));
        let text = call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "c"}).to_string(),
        )
        .await;
        let envelope = parse(&text);
        assert_eq!(envelope["ok"], false, "{text}");
        assert_eq!(envelope["retryability"], retryability, "{answer:?}: {text}");
        assert_eq!(
            envelope["error"]["code"], "connection.failed",
            "one word for a failed connect on every host"
        );
        assert!(
            envelope["error"]["platform"].is_object(),
            "the platform's answer is kept"
        );
        assert_eq!(
            radio.count(RequestKind::Connect),
            1,
            "the owner never retries"
        );
    }
}

/// Physical run (Samsung, Polar H10): the link dropped with GATT status 22
/// while a release was pending, and the lifecycle said the app released
/// it. A disconnect the platform reports with an error status (Android
/// non-zero GATT status, a CoreBluetooth disconnect `NSError`) is a loss
/// even when a release was requested; a clean disconnect (status 0, or no
/// error) confirms the release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_errored_disconnect_during_a_release_is_a_loss() {
    for (platform, status, reason) in [
        (MobilePlatform::Android, Some(22), "peer"),
        (MobilePlatform::Apple, Some(7), "peer"),
        (MobilePlatform::Android, Some(0), "local"),
        (MobilePlatform::Apple, None, "local"),
    ] {
        let radio = Scripted::polar();
        let (host, _) = open(&radio, platform).await;
        let session = host.open_session("rn").unwrap();
        connect(&session, "c").await;
        radio.set_responder(Box::new(|request| match request {
            ubm_mobile::RadioRequest::Disconnect { .. } => Reply::Hold,
            other => polar_responder(other),
        }));
        let releasing = session.clone();
        let release = tokio::spawn(async move {
            call(
                &releasing,
                "connection.disconnect",
                &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d"}).to_string(),
            )
            .await
        });
        for _ in 0..3000 {
            if !radio.held_of(RequestKind::Disconnect).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let held = radio.held_of(RequestKind::Disconnect);
        assert_eq!(held.len(), 1, "the release is pending");
        host.ingest(RadioIngress::Connection {
            peer_id: POLAR.to_owned(),
            connected: false,
            status,
        });
        let records = drain_until(&session, |r| !of_type(r, "link").is_empty()).await;
        assert_eq!(
            of_type(&records, "link")[0]["reason"],
            reason,
            "{platform:?} status {status:?}"
        );
        radio.answer(held[0], RadioCompletion::Unit);
        ok(&release.await.unwrap());
    }
}

/// Owner decision (5.0): one word per event. An operation the platform
/// fails because the link is gone is `connection.lost`; the same failure
/// while the app's own release is underway (Android fails every pending
/// operation when the app disconnects) is `operation.disconnected`, the
/// word for "your release cut this off", on every host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operation_cut_off_by_the_apps_release_is_operation_disconnected() {
    for platform in [MobilePlatform::Android, MobilePlatform::Apple] {
        let radio = Scripted::new(failing(PlatformFailure::new(
            FailureKind::NotConnected,
            "link down",
        )));
        let (_host, session) = discovered_session(&radio, platform).await;
        radio.set_responder(Box::new(|request| match request {
            ubm_mobile::RadioRequest::Read { .. } | ubm_mobile::RadioRequest::Disconnect { .. } => {
                Reply::Hold
            }
            other => polar_responder(other),
        }));
        let reader = session.clone();
        let read = tokio::spawn(async move {
            call(
                &reader,
                "gatt.read",
                &json!({"peerId": POLAR, "selector": selector(), "operationId": "r"}).to_string(),
            )
            .await
        });
        for _ in 0..3000 {
            if !radio.held_of(RequestKind::Read).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let releasing = session.clone();
        let release = tokio::spawn(async move {
            call(
                &releasing,
                "connection.disconnect",
                &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "x"}).to_string(),
            )
            .await
        });
        for _ in 0..3000 {
            if !radio.held_of(RequestKind::Disconnect).is_empty()
                && !radio.held_of(RequestKind::Read).is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let read_id = radio.held_of(RequestKind::Read)[0];
        radio.answer(
            read_id,
            RadioCompletion::Failed(PlatformFailure::new(
                FailureKind::NotConnected,
                "app disconnect",
            )),
        );
        let (error, _) = failure(&read.await.unwrap());
        // The owner ends the read when the release starts (as Android's
        // stack does), so the platform's late answer finds it settled.
        assert_eq!(error["code"], "operation.disconnected", "{platform:?}");
        assert_eq!(error["domain"], "connection");
        let disconnect_id = radio.held_of(RequestKind::Disconnect)[0];
        radio.answer(disconnect_id, RadioCompletion::Unit);
        ok(&release.await.unwrap());
    }
}

// -- issue #212: companion presence observation ------------------------------

fn presence_responder(request: &ubm_mobile::RadioRequest) -> Reply {
    match request {
        ubm_mobile::RadioRequest::ObservePresence { .. }
        | ubm_mobile::RadioRequest::StopPresence { .. } => Reply::Now(RadioCompletion::Unit),
        other => polar_responder(other),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_observe_arms_one_peer_and_unobserve_disarms() {
    let radio = Scripted::new(Box::new(presence_responder));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    let observing = ok(&call(
        &session,
        "presence.observe",
        &json!({"peerId": POLAR, "operationId": "p1"}).to_string(),
    )
    .await);
    assert_eq!(observing["state"], "observing");
    assert_eq!(radio.count(RequestKind::ObservePresence), 1);
    let idle = ok(&call(
        &session,
        "presence.unobserve",
        &json!({"peerId": POLAR, "operationId": "p2"}).to_string(),
    )
    .await);
    assert_eq!(idle["state"], "idle");
    assert_eq!(radio.count(RequestKind::StopPresence), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_observation_is_an_android_service() {
    // Apple delivers restoration through willRestoreState; there is no
    // presence observation to arm, so both verbs refuse before any effect.
    let radio = Scripted::new(Box::new(presence_responder));
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("rn").unwrap();
    for (index, op) in ["presence.observe", "presence.unobserve"]
        .iter()
        .enumerate()
    {
        let (error, _) = failure(
            &call(
                &session,
                op,
                &json!({"peerId": RESTORED, "operationId": format!("apple-{index}")}).to_string(),
            )
            .await,
        );
        assert_eq!(error["code"], "capability.unsupported", "{op}");
    }
    assert_eq!(radio.count(RequestKind::ObservePresence), 0);
    assert_eq!(radio.count(RequestKind::StopPresence), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_arguments_are_validated_before_any_effect() {
    let radio = Scripted::new(Box::new(presence_responder));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    for op in ["presence.observe", "presence.unobserve"] {
        let (error, _) = failure(&call(&session, op, "{}").await);
        assert_eq!(error["code"], "argument.invalid", "{op}");
    }
    assert_eq!(radio.count(RequestKind::ObservePresence), 0);
    assert_eq!(radio.count(RequestKind::StopPresence), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_claims_presence_restored_peers_once_per_process() {
    // Issue #212: a presence wake surfaces the same restored peers and the
    // same claim semantics as iOS state restoration.
    let radio = Scripted::new(Box::new(presence_responder));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    host.ingest(restored_ingress(&[POLAR]));
    let first = host.open_session("manager-a").unwrap();
    let second = host.open_session("manager-b").unwrap();
    wait_for_restored(&first, 1).await;

    let claimed = ok(&claim(&second, 1023).await);
    assert_eq!(claimed_ids(&claimed), [POLAR]);
    assert_eq!(claimed["peers"][0]["source"], "restored");
    assert!(claimed_ids(&ok(&claim(&first, 1023).await)).is_empty());
    assert!(claimed_ids(&ok(&claim(&second, 1023).await)).is_empty());
    let (error, _) = failure(&call(&second, "peers.claim-restored", "{}").await);
    assert_eq!(error["code"], "argument.invalid", "maxPeers is required");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undispatched_connect_refusal_does_not_create_cleanup_debt() {
    let mut connects = 0;
    let radio = Scripted::new(Box::new(move |request| match request {
        ubm_mobile::RadioRequest::Connect { .. } => {
            connects += 1;
            if connects == 1 {
                Reply::Now(RadioCompletion::Failed(PlatformFailure::not_dispatched(
                    FailureKind::PeerUnknown,
                    "native connect was refused before dispatch",
                )))
            } else {
                Reply::Now(RadioCompletion::Unit)
            }
        }
        ubm_mobile::RadioRequest::Disconnect { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::not_dispatched(FailureKind::PeerUnknown, "no native connection"),
        )),
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("undispatched-connect").unwrap();
    let first = call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "first", "operationId": "first"}).to_string(),
    )
    .await;
    let (error, _) = failure(&first);
    assert_eq!(error["code"], "peer.not-found");
    assert_eq!(error["operation"], "connection.connect");
    assert_eq!(radio.count(RequestKind::Disconnect), 0);
    let retry = ok(&call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "retry", "operationId": "retry"}).to_string(),
    )
    .await);
    assert!(retry["connectionGeneration"].is_string());
    assert_eq!(radio.count(RequestKind::Connect), 2);
    assert_eq!(radio.count(RequestKind::Disconnect), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_connect_retains_failed_cleanup_before_retry() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::Connect { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::new(FailureKind::Platform, "native connect outcome uncertain"),
        )),
        ubm_mobile::RadioRequest::Disconnect { .. } => Reply::Now(RadioCompletion::Failed(
            PlatformFailure::new(FailureKind::Platform, "native cleanup refused"),
        )),
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Apple).await;
    let session = host.open_session("uncertain-connect").unwrap();
    failure(
        &call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "first", "operationId": "first"}).to_string(),
        )
        .await,
    );
    assert_eq!(radio.count(RequestKind::Disconnect), 1);
    failure(
        &call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "retry", "operationId": "retry"}).to_string(),
        )
        .await,
    );
    assert_eq!(radio.count(RequestKind::Disconnect), 2);
    assert_eq!(radio.count(RequestKind::Connect), 1);
}

/// Finding 194 (mobile owner): a connect whose budget expires while the radio
/// holds it must not wedge its peer. The expiry reports the connection
/// failure (finding 161: the peer did not answer), the owner's pending claim
/// is freed, and a retry for the same peer is admitted — never
/// `connection.already-owned`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_connect_budget_frees_the_peer_for_retry() {
    use std::sync::atomic::AtomicBool;
    let hold_first = std::sync::Arc::new(AtomicBool::new(false));
    let hold = std::sync::Arc::clone(&hold_first);
    let radio = Scripted::new(Box::new(move |request| match request {
        ubm_mobile::RadioRequest::Connect { .. } if !hold.swap(true, Ordering::SeqCst) => {
            Reply::Hold
        }
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    ok(&call(
        &session,
        "scan.start",
        &json!({"serviceUuids": ["180D"], "duplicatePolicy": "all", "operationId": "scan-1"})
            .to_string(),
    )
    .await);
    assert_eq!(host.ingest(polar_advertisement()), IngressStatus::Accepted);
    let expired = tokio::time::timeout(
        Duration::from_secs(5),
        call(
            &session,
            "connection.connect",
            &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "connect-1", "budgetMs": 50})
                .to_string(),
        ),
    )
    .await
    .expect("the owner answers a budgeted connect");
    let (error, _) = failure(&expired);
    assert_eq!(
        error["code"], "connection.failed",
        "the peer did not answer"
    );
    assert_eq!(
        radio.held_of(RequestKind::Connect).len(),
        1,
        "the radio never answered"
    );
    let retry = ok(&call(
        &session,
        "connection.connect",
        &json!({"peerId": POLAR, "lease": "lease-2", "operationId": "connect-2"}).to_string(),
    )
    .await);
    assert!(
        retry["connectionGeneration"].is_string(),
        "retry is admitted"
    );
}

/// A notification stamped with the previous connection's enable epoch must
/// never reach the new subscription after a reconnect: the hub drops it on
/// the routing-epoch check instead of delivering a stale value (RV2
/// coverage gap).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_epoch_notification_never_reaches_the_new_subscription() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("rn").unwrap();
    connect(&session, "c1").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d1"}).to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr",
                    "deliveryMode": "require-notification", "operationId": "sub-1"})
        .to_string(),
    )
    .await);
    let stale_epoch = enable_epoch(&radio);
    // The first generation delivers live values.
    host.ingest(hr_value(&[0x00, 0x55], stale_epoch));
    let records = drain_until(&session, |r| !of_type(r, "value").is_empty()).await;
    assert_eq!(of_type(&records, "value").len(), 1);

    // The OS reports link loss; the routing clear bumps the epoch.
    host.ingest(RadioIngress::Connection {
        peer_id: POLAR.to_owned(),
        connected: false,
        status: Some(8),
    });
    let records = drain_until(&session, |r| !of_type(r, "stream-end").is_empty()).await;
    assert!(!of_type(&records, "stream-end").is_empty());

    // Reconnect, rediscover, and resubscribe under a new consumer: the radio
    // sees a second enable with a newer epoch.
    connect(&session, "c2").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "d2"}).to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.subscribe",
        &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr2",
                    "deliveryMode": "require-notification", "operationId": "sub-2"})
        .to_string(),
    )
    .await);
    let live_epoch = enable_epoch(&radio);
    assert_ne!(
        stale_epoch, live_epoch,
        "reconnect re-enables under a new epoch"
    );

    // A value stamped with the dead generation arrives late: it must never
    // surface, while a value under the live epoch still does.
    host.ingest(hr_value(&[0x09, 0x09], stale_epoch));
    host.ingest(hr_value(&[0x00, 0x55], live_epoch));
    let records = drain_until(&session, |r| {
        of_type(r, "value").iter().any(|v| v["valueB64"] == "AFU=")
    })
    .await;
    assert!(
        of_type(&records, "value")
            .iter()
            .all(|v| v["valueB64"] != "CQk="),
        "stale-epoch value reached the new subscription: {records:#?}"
    );
    // Give the stale value every chance to surface late, then confirm absence.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let trailing = parse(&session.drain(256, 65536));
    let trailing = trailing["records"].as_array().cloned().unwrap_or_default();
    assert!(
        of_type(&trailing, "value")
            .iter()
            .all(|v| v["valueB64"] != "CQk="),
        "stale-epoch value surfaced late: {trailing:#?}"
    );
}

#[tokio::test]
async fn a_newer_security_failure_survives_an_older_successful_probe() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("security-recovery-race").unwrap();
    let args = json!({"peerId": POLAR, "operationId": "held-recovery"}).to_string();
    let probe = call(&session, "security.state", &args);
    let fault = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            while radio.held_of(RequestKind::SecurityState).is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fresh security probe dispatches");
        host.ingest(RadioIngress::SecurityFailed {
            peer_id: None,
            failure: PlatformFailure::new(
                FailureKind::PermissionDenied,
                "newer permission failure",
            ),
        });
        let id = radio.held_of(RequestKind::SecurityState)[0];
        radio.answer(
            id,
            RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Unsupported,
                secure_connections: ubm_mobile::SecureConnectionsState::Unsupported,
                pairing_possible: Some(true),
            }),
        );
    };
    let (answer, ()) = tokio::join!(probe, fault);
    assert_eq!(failure(&answer).0["code"], "permission.denied");
    let snapshot = ok(&call(&session, "session.reconcile", "{}").await);
    assert_eq!(snapshot["securityFailures"].as_array().unwrap().len(), 1);
    assert!(snapshot["security"].as_array().unwrap().is_empty());
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

#[tokio::test]
async fn owned_security_query_ignores_unscoped_failure_and_keeps_it_durable() {
    let radio = Scripted::new(Box::new(|request| match request {
        ubm_mobile::RadioRequest::SecurityState { .. } => Reply::Hold,
        other => polar_responder(other),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("owned-security-race").unwrap();
    connect(&session, "owned-security-connect").await;
    let query_args = json!({"peerId": POLAR, "operationId": "owned-security-query"}).to_string();
    let query = call(&session, "security.state", &query_args);
    let failure = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            while radio.held_of(RequestKind::SecurityState).is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned security query dispatches");
        host.ingest(RadioIngress::SecurityFailed {
            peer_id: Some(POLAR.into()),
            failure: PlatformFailure::new(
                FailureKind::PermissionDenied,
                "stale A security observation",
            ),
        });
        host.ingest(RadioIngress::SecurityChanged {
            peer_id: POLAR.into(),
            state: ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Authenticated,
                secure_connections: ubm_mobile::SecureConnectionsState::Yes,
                pairing_possible: Some(true),
            },
        });
        let id = radio.held_of(RequestKind::SecurityState)[0];
        radio.answer(
            id,
            RadioCompletion::Security(ubm_mobile::SecurityState {
                bond: ubm_mobile::BondState::Bonded,
                encryption: ubm_mobile::EncryptionState::Encrypted,
                authentication: ubm_mobile::AuthenticationState::Authenticated,
                secure_connections: ubm_mobile::SecureConnectionsState::Yes,
                pairing_possible: Some(true),
            }),
        );
    };
    let (answer, ()) = tokio::join!(query, failure);
    assert_eq!(
        ok(&answer)["encryption"],
        "encrypted",
        "B's typed query completes despite stale A failure"
    );
    let snapshot = ok(&call(&session, "session.reconcile", "{}").await);
    assert_eq!(snapshot["security"][0]["state"]["encryption"], "encrypted");
    assert_eq!(snapshot["securityFailures"].as_array().unwrap().len(), 1);
    assert_eq!(parse(&host.shutdown().await)["state"], "released");
}

fn effectful_control_args(op: &str, budget_ms: Option<u64>) -> Value {
    let mut args = json!({"peerId":POLAR,"lease":"lease-1","operationId":op});
    match op {
        "connection.request-mtu" => args["mtu"] = json!(247),
        "connection.request-priority" => args["priority"] = json!("balanced"),
        "connection.request-subrate" => args["mode"] = json!("low-power"),
        "connection.request-phy" => args["tx"] = json!("le-1m"),
        _ => {}
    }
    if let Some(ms) = budget_ms {
        args["budgetMs"] = json!(ms);
    }
    args
}

const EFFECTFUL_CONTROLS: [(&str, RequestKind); 4] = [
    ("connection.request-mtu", RequestKind::RequestMtu),
    (
        "connection.request-priority",
        RequestKind::RequestConnectionPriority,
    ),
    ("connection.request-subrate", RequestKind::RequestSubrate),
    ("connection.request-phy", RequestKind::RequestPhy),
];

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn effectful_control_post_dispatch_cancel_and_deadline_are_uncertain_and_never_retryable() {
    for (op, kind) in EFFECTFUL_CONTROLS {
        for cancelled in [true, false] {
            let radio = Scripted::new(Box::new(move |request| {
                if request.kind() == kind {
                    Reply::Hold
                } else {
                    polar_responder(request)
                }
            }));
            radio.subrate_available.store(true, Ordering::SeqCst);
            let (host, _) = open(&radio, MobilePlatform::Android).await;
            let session = host.open_session("effectful-control").unwrap();
            connect(&session, "connect-control").await;
            let pending = tokio::spawn({
                let session = session.clone();
                let args = effectful_control_args(op, Some(1000)).to_string();
                async move { call(&session, op, &args).await }
            });
            wait_for(|| !radio.held_of(kind).is_empty()).await;
            if cancelled {
                ok(&call(
                    &session,
                    "op.cancel",
                    &json!({"operationId":op}).to_string(),
                )
                .await);
            } else {
                tokio::time::advance(Duration::from_millis(1000)).await;
            }
            let result = parse(&pending.await.unwrap());
            assert_eq!(
                result["error"]["code"],
                if cancelled {
                    "operation.aborted"
                } else {
                    "operation.timed-out"
                },
                "{op}"
            );
            assert_eq!(result["commit"], "uncertain", "{op}");
            assert_eq!(result["retryability"], "never", "{op}");
            assert_eq!(radio.count(kind), 1, "{op}: no implicit replay");
        }
    }
}

#[tokio::test]
async fn effectful_control_pre_dispatch_cancel_reports_no_effect_and_caller_decides() {
    for (op, kind) in EFFECTFUL_CONTROLS {
        let radio = Scripted::polar();
        radio.subrate_available.store(true, Ordering::SeqCst);
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("pre-dispatch-control").unwrap();
        connect(&session, "connect-control").await;
        let args = admitted_args(&session, op, &effectful_control_args(op, None).to_string());
        ok(&call(
            &session,
            "op.cancel",
            &json!({"operationId":op}).to_string(),
        )
        .await);
        let result = parse(&call(&session, op, &args).await);
        assert_eq!(result["error"]["code"], "operation.aborted", "{op}");
        assert_eq!(result["commit"], "not-dispatched", "{op}");
        assert_eq!(result["retryability"], "caller-decides", "{op}");
        assert_eq!(radio.count(kind), 0, "{op}");
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn read_only_control_timeout_has_no_commit_uncertainty() {
    let radio = Scripted::new(Box::new(|request| {
        if request.kind() == RequestKind::ReadPhy {
            Reply::Hold
        } else {
            polar_responder(request)
        }
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("read-control").unwrap();
    connect(&session, "connect-control").await;
    let result = parse(
        &call(
            &session,
            "connection.read-phy",
            &effectful_control_args("connection.read-phy", Some(1000)).to_string(),
        )
        .await,
    );
    assert_eq!(result["error"]["code"], "operation.timed-out");
    assert!(result["commit"].is_null());
    assert_eq!(result["retryability"], "caller-decides");
}

#[tokio::test]
async fn effectful_controls_preserve_the_platforms_accepted_rejected_and_observed_answers() {
    for accepted in [true, false] {
        let radio = Scripted::new(Box::new(move |request| match request {
            ubm_mobile::RadioRequest::RequestMtu { .. } => {
                Reply::Now(RadioCompletion::Mtu(Some(185)))
            }
            ubm_mobile::RadioRequest::RequestConnectionPriority { .. }
            | ubm_mobile::RadioRequest::RequestSubrate { .. } => {
                Reply::Now(RadioCompletion::Accepted(accepted))
            }
            ubm_mobile::RadioRequest::RequestPhy { .. } => {
                Reply::Now(RadioCompletion::PhyRequest {
                    accepted,
                    observation: accepted.then_some(ubm_mobile::PhyObservation {
                        tx: ubm_mobile::Phy::Le2m,
                        rx: ubm_mobile::Phy::Le2m,
                    }),
                })
            }
            other => polar_responder(other),
        }));
        radio.subrate_available.store(true, Ordering::SeqCst);
        let (host, _) = open(&radio, MobilePlatform::Android).await;
        let session = host.open_session("completed-control").unwrap();
        connect(&session, "connect-control").await;
        for (op, kind) in EFFECTFUL_CONTROLS {
            let result =
                ok(&call(&session, op, &effectful_control_args(op, None).to_string()).await);
            if op == "connection.request-mtu" {
                assert_eq!(result["mtu"], 185);
            } else {
                assert_eq!(result["accepted"], accepted, "{op}");
            }
            if op == "connection.request-phy" {
                if accepted {
                    assert_eq!(result["observation"]["tx"], "le-2m");
                } else {
                    assert!(result["observation"].is_null());
                }
            }
            assert_eq!(radio.count(kind), 1, "{op}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_source_failure_is_epoch_scoped_and_ends_stream() {
    let radio = Scripted::polar();
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("source-failure").unwrap();
    connect(&session, "source-connect").await;
    ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId": POLAR, "lease": "lease-1", "operationId": "source-discover"}).to_string(),
    )
    .await);
    ok(&call(&session, "gatt.subscribe", &json!({"peerId": POLAR, "selector": selector(), "consumer": "hr", "deliveryMode": "require-notification", "operationId": "source-sub"}).to_string()).await);
    let epoch = enable_epoch(&radio);
    let instance = match hr_value(&[], epoch) {
        RadioIngress::Notification { instance, .. } => instance,
        _ => unreachable!(),
    };
    let failure = ubm_mobile::PlatformFailure {
        gatt_status: Some(133),
        native_name: Some("NOTIFICATION_DELIVERY_UNCERTAIN".into()),
        ..ubm_mobile::PlatformFailure::new(
            ubm_mobile::FailureKind::GattStatus,
            "notification delivery uncertain",
        )
    };
    host.ingest(RadioIngress::NotificationSourceFailed {
        instance: instance.clone(),
        epoch: epoch.saturating_add(1),
        failure: failure.clone(),
    });
    host.ingest(hr_value(&[1], epoch));
    let records = drain_until(&session, |r| !of_type(r, "value").is_empty()).await;
    assert_eq!(of_type(&records, "value").len(), 1);
    host.ingest(RadioIngress::NotificationSourceFailed {
        instance,
        epoch,
        failure,
    });
    let records = drain_until(&session, |r| !of_type(r, "stream-end").is_empty()).await;
    let ends = of_type(&records, "stream-end");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["reason"], "source-failed");
    assert_eq!(ends[0]["droppedItems"], 0);
    assert_eq!(ends[0]["droppedBytes"], 0);
    assert_eq!(
        ends[0]["error"],
        json!({"code":"platform.failure", "domain":"platform", "operation":"gatt.notification.source", "detail":"gatt-status: notification delivery uncertain (gatt-status=133)", "platform":{"domain":"android", "code":"NOTIFICATION_DELIVERY_UNCERTAIN", "message":"notification delivery uncertain", "metadata":{"androidGattStatus":133}}})
    );
    let snapshot = ok(&call(&session, "session.reconcile", "{}").await);
    let terminal = snapshot["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["consumer"] == "hr")
        .unwrap();
    assert_eq!(terminal["error"], ends[0]["error"]);
}

#[tokio::test]
async fn ordered_reservation_is_reclaimed_only_by_exact_capability_after_disposal() {
    let radio = Scripted::new(Box::new(polar_responder));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let original = host.open_session("ordered-original").unwrap();
    let replacement = host.open_session("ordered-replacement").unwrap();
    connect(&original, "ordered-connect").await;
    assert_eq!(
        ok(&call(&original, "gatt.ordered.version", "{}").await),
        json!({"wireVersion":2})
    );
    let reserved = ok(&call(
        &original,
        "gatt.ordered.reserve",
        &json!({"peerId":POLAR}).to_string(),
    )
    .await);
    let id = reserved["collectionId"].as_str().unwrap();
    let capability = reserved["reclaimCapability"].as_str().unwrap();
    let reclaim =
        |cap: &str| json!({"peerId":POLAR,"collectionId":id,"reclaimCapability":cap}).to_string();
    assert!(
        !serde_json::from_str::<Value>(
            &call(&replacement, "gatt.ordered.reclaim", &reclaim(capability)).await
        )
        .unwrap()["ok"]
            .as_bool()
            .unwrap()
    );
    let disposal = ok(&call(&original, "session.dispose", "{}").await);
    assert_eq!(disposal["state"], "release-failed");
    assert!(
        !serde_json::from_str::<Value>(
            &call(
                &replacement,
                "gatt.ordered.reclaim",
                &reclaim(&"0".repeat(64))
            )
            .await
        )
        .unwrap()["ok"]
            .as_bool()
            .unwrap()
    );
    ok(&call(&replacement, "gatt.ordered.reclaim", &reclaim(capability)).await);
    // Retry after a lost completion must not transfer ownership again.
    ok(&call(&replacement, "gatt.ordered.reclaim", &reclaim(capability)).await);
    let stranger = host.open_session("ordered-stranger").unwrap();
    let denied: Value =
        serde_json::from_str(&call(&stranger, "gatt.ordered.reclaim", &reclaim(capability)).await)
            .unwrap();
    assert_eq!(denied["ok"], false);
    let group = json!({"peerId":POLAR,"collectionId":id});
    let mut close = group.clone();
    close["operationId"] = json!("ordered-close");
    assert_eq!(
        ok(&call(&replacement, "gatt.ordered.close", &close.to_string()).await),
        "released"
    );
    ok(&call(&replacement, "gatt.ordered.ack-group", &group.to_string()).await);
    ok(&call(&replacement, "gatt.ordered.ack-group", &group.to_string()).await);
    let forget = json!({"peerId":POLAR,"collectionId":id,"reclaimCapability":capability});
    ok(&call(
        &replacement,
        "gatt.ordered.forget-group",
        &forget.to_string(),
    )
    .await);
    ok(&call(
        &replacement,
        "gatt.ordered.forget-group",
        &forget.to_string(),
    )
    .await);
    let foreign = json!({"peerId":"other","collectionId":id,"reclaimCapability":capability});
    assert!(
        !serde_json::from_str::<Value>(
            &call(
                &replacement,
                "gatt.ordered.forget-group",
                &foreign.to_string()
            )
            .await
        )
        .unwrap()["ok"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        ok(&call(&original, "session.dispose", "{}").await)["state"],
        "released"
    );
}

#[tokio::test]
async fn ordered_session_replays_delivery_before_ack_and_preserves_aba_and_loss() {
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use ubm_core::ordered_notifications::{LossScope, LossUnit, SourceGeneration};
    use ubm_mobile::{
        OrderedProvenance, OrderedRecord, OrderedRegistration, RadioCompletion, RadioRequest,
    };
    let a = OrderedRegistration {
        member_id: 0,
        source_member: 11,
        epoch: 2,
    };
    let b = OrderedRegistration {
        member_id: 1,
        source_member: 12,
        epoch: 3,
    };
    let records = Arc::new(Mutex::new(vec![
        OrderedRecord::Value {
            receipt: Some(ubm_core::central::NotificationReceipt {
                received_at_utc_ms: 1800.5,
                received_at_monotonic_ms: 35.25,
                clock_id: "radio".into(),
            }),
            member: a,
            ordinal: 1,
            value: vec![1],
            delivery: ubm_desktop::ObservedDelivery::Notification,
            provenance: OrderedProvenance::Notification,
        },
        OrderedRecord::Value {
            receipt: Some(ubm_core::central::NotificationReceipt {
                received_at_utc_ms: 1200.125,
                received_at_monotonic_ms: 37.5,
                clock_id: "radio".into(),
            }),
            member: b,
            ordinal: 2,
            value: vec![2],
            delivery: ubm_desktop::ObservedDelivery::Notification,
            provenance: OrderedProvenance::Notification,
        },
        OrderedRecord::Value {
            receipt: None,
            member: a,
            ordinal: 3,
            value: vec![3],
            delivery: ubm_desktop::ObservedDelivery::Notification,
            provenance: OrderedProvenance::Notification,
        },
        OrderedRecord::Loss {
            scope: LossScope::Unknown,
            unit: LossUnit::Values,
            count: Some(2),
            byte_count: None,
        },
    ]));
    let source = records.clone();
    let batch = Arc::new(AtomicU64::new(1));
    let ids = batch.clone();
    let radio = Scripted::new(Box::new(move |request| match request {
        RadioRequest::Discover { .. } => {
            let mut services = polar_services();
            let mut second = services[0].characteristics[0].clone();
            second.uuid = "2A38".into();
            services[0].characteristics.push(second);
            Reply::Now(RadioCompletion::DiscoveredScoped {
                services,
                identity: ubm_desktop::boundary::GattSnapshotIdentity {
                    owner: "graph".into(),
                    attachment: 1,
                    revision: 1,
                },
            })
        }
        RadioRequest::OrderedOpen { .. } => Reply::Now(RadioCompletion::OrderedOpened {
            generation: SourceGeneration::Counter(7),
            members: vec![a, b],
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
        RadioRequest::OrderedDrain { .. } => {
            let records = std::mem::take(&mut *source.lock().unwrap());
            Reply::Now(RadioCompletion::OrderedRecords {
                batch_id: if records.is_empty() {
                    None
                } else {
                    Some(ids.fetch_add(1, Ordering::SeqCst))
                },
                records,
            })
        }
        _ => polar_responder(request),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("ordered-session-data").unwrap();
    let connected = connect(&session, "ordered-data-connect").await;
    let discovered = ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId":POLAR,"lease":"lease-1","operationId":"ordered-data-discover"})
            .to_string(),
    )
    .await);
    let reserved = ok(&call(
        &session,
        "gatt.ordered.reserve",
        &json!({"peerId":POLAR}).to_string(),
    )
    .await);
    let id = reserved["collectionId"].as_str().unwrap();
    let mut selector_b = selector();
    selector_b["characteristicUuid"] = json!("2A38");
    let options = json!({"wireVersion":2,"peerId":POLAR,"collectionId":id,"connectionGeneration":connected["connectionGeneration"],"databaseGeneration":discovered["databaseGeneration"],"publicConnectionGeneration":"public-connection","publicDatabaseGeneration":"public-database","members":[{"memberId":"0","publicMemberId":"a","selector":selector(),"requestedDelivery":"prefer-notification"},{"memberId":"1","publicMemberId":"b","selector":selector_b,"requestedDelivery":"prefer-notification"}],"maxItems":8,"maxBytes":128,"maxControls":8,"operationId":"ordered-data-open"});
    let before = radio.kinds();
    for version in [1, 3] {
        let mut incompatible = options.clone();
        incompatible["wireVersion"] = json!(version);
        incompatible["operationId"] = json!(format!("ordered-version-{version}"));
        let (error, _) =
            failure(&call(&session, "gatt.ordered.open", &incompatible.to_string()).await);
        assert_eq!(error["code"], "protocol.incompatible");
        assert_eq!(radio.kinds(), before);
    }
    ok(&call(&session, "gatt.ordered.open", &options.to_string()).await);
    host.ingest(RadioIngress::OrderedWake {
        generation: SourceGeneration::Counter(7),
        group_id: id.parse().unwrap(),
    });
    let group = json!({"peerId":POLAR,"collectionId":id});
    let first = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result = ok(&call(&session, "gatt.ordered.poll", &group.to_string()).await);
            if !result["deliveryId"].is_null() {
                break result;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        first,
        ok(&call(&session, "gatt.ordered.poll", &group.to_string()).await)
    );
    let mut delivered = Vec::new();
    let mut next = first;
    for index in 0..4 {
        let record: Value = serde_json::from_str(next["record"].as_str().unwrap()).unwrap();
        delivered.push(record);
        ok(&call(
            &session,
            "gatt.ordered.ack-delivery",
            &json!({"peerId":POLAR,"collectionId":id,"deliveryId":next["deliveryId"]}).to_string(),
        )
        .await);
        if index < 3 {
            next = ok(&call(&session, "gatt.ordered.poll", &group.to_string()).await);
        }
    }
    assert_eq!(
        delivered
            .iter()
            .map(|v| v["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["value", "value", "value", "loss"]
    );
    assert_eq!(delivered[0]["memberId"], "0");
    assert_eq!(delivered[1]["memberId"], "1");
    assert_eq!(delivered[2]["memberId"], "0");
    // A wall-clock jump between callbacks must not reorder the queue or retime on retry.
    assert_eq!(
        delivered[0]["receipt"],
        serde_json::json!({"origin":"native","clockId":"radio","receivedAtUtcMs":1800.5,"receivedAtMonotonicMs":35.25})
    );
    assert_eq!(
        delivered[1]["receipt"],
        serde_json::json!({"origin":"native","clockId":"radio","receivedAtUtcMs":1200.125,"receivedAtMonotonicMs":37.5})
    );
    assert!(delivered[2].get("receipt").is_none());
    assert_eq!(delivered[0]["ordinal"], "1");
    assert_eq!(delivered[1]["ordinal"], "2");
    assert_eq!(delivered[2]["ordinal"], "3");
    assert_eq!(delivered[0]["sourceMembership"]["member"], "11");
    assert_eq!(delivered[0]["sourceMembership"]["epoch"], "2");
    assert_eq!(delivered[1]["sourceMembership"]["member"], "12");
    assert_eq!(delivered[3]["loss"]["count"], "2");
}

#[tokio::test]
async fn ordered_failed_open_keeps_cleanup_receipt_through_ack_and_forget() {
    use ubm_mobile::{OrderedOpenOwnership, RadioRequest};
    let radio = Scripted::new(Box::new(|request| match request {
        RadioRequest::Discover { .. } => Reply::Now(RadioCompletion::DiscoveredScoped {
            services: polar_services(),
            identity: ubm_desktop::boundary::GattSnapshotIdentity {
                owner: "graph".into(),
                attachment: 1,
                revision: 1,
            },
        }),
        RadioRequest::OrderedOpen { .. } => Reply::Now(RadioCompletion::OrderedOpenFailed {
            failure: PlatformFailure::new(FailureKind::GattStatus, "injected failure"),
            ownership: OrderedOpenOwnership::NotCreated,
        }),
        _ => polar_responder(request),
    }));
    let (host, _) = open(&radio, MobilePlatform::Android).await;
    let session = host.open_session("ordered-failure").unwrap();
    let connected = connect(&session, "ordered-failure-connect").await;
    let discovered = ok(&call(
        &session,
        "gatt.discover",
        &json!({"peerId":POLAR,"lease":"lease-1","operationId":"ordered-failure-discover"})
            .to_string(),
    )
    .await);
    let reserved = ok(&call(
        &session,
        "gatt.ordered.reserve",
        &json!({"peerId":POLAR}).to_string(),
    )
    .await);
    let id = reserved["collectionId"].as_str().unwrap();
    let capability = reserved["reclaimCapability"].as_str().unwrap();
    let group = json!({"peerId":POLAR,"collectionId":id});
    let options = json!({"wireVersion":2,"peerId":POLAR,"collectionId":id,"connectionGeneration":connected["connectionGeneration"],"databaseGeneration":discovered["databaseGeneration"],"publicConnectionGeneration":"public-connection","publicDatabaseGeneration":"public-database","members":[{"memberId":"0","publicMemberId":"a","selector":selector(),"requestedDelivery":"prefer-notification"}],"maxItems":8,"maxBytes":128,"maxControls":8,"operationId":"ordered-failure-open"});
    let response: Value =
        serde_json::from_str(&call(&session, "gatt.ordered.open", &options.to_string()).await)
            .unwrap();
    assert_eq!(response["ok"], false);
    let status = ok(&call(&session, "gatt.ordered.status", &group.to_string()).await);
    assert!(!status["setupError"].is_null());
    let mut altered = options.clone();
    altered["operationId"] = json!("ordered-altered-open");
    altered["members"][0]["publicMemberId"] = json!("forged");
    let refused: Value =
        serde_json::from_str(&call(&session, "gatt.ordered.open", &altered.to_string()).await)
            .unwrap();
    assert_eq!(refused["ok"], false);
    assert_eq!(
        ok(&call(&session, "session.dispose", "{}").await)["state"],
        "release-failed"
    );
    let replacement = host.open_session("ordered-failure-recovery").unwrap();
    let reclaim = json!({"peerId":POLAR,"collectionId":id,"reclaimCapability":capability});
    let context = ok(&call(&replacement, "gatt.ordered.reclaim", &reclaim.to_string()).await);
    assert_eq!(
        context["connectionGeneration"],
        connected["connectionGeneration"]
    );
    assert_eq!(
        context["databaseGeneration"],
        discovered["databaseGeneration"]
    );
    assert_eq!(context["publicConnectionGeneration"], "public-connection");
    assert_eq!(context["publicDatabaseGeneration"], "public-database");
    assert_eq!(context["members"][0]["publicMemberId"], "a");
    assert_eq!(context["members"][0]["selector"], selector());
    assert_eq!(context["maxBytes"], 128);
    let close = json!({"peerId":POLAR,"collectionId":id,"operationId":"ordered-failure-close"});
    assert_eq!(
        ok(&call(&replacement, "gatt.ordered.close", &close.to_string()).await),
        "released"
    );
    ok(&call(&replacement, "gatt.ordered.ack-group", &group.to_string()).await);
    let forget = json!({"peerId":POLAR,"collectionId":id,"reclaimCapability":capability});
    ok(&call(
        &replacement,
        "gatt.ordered.forget-group",
        &forget.to_string(),
    )
    .await);
    assert_eq!(
        ok(&call(&session, "session.dispose", "{}").await)["state"],
        "released"
    );
}
