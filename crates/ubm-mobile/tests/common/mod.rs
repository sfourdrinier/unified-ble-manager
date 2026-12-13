// crates/ubm-mobile/tests/common/mod.rs
//! ScriptedPlatformRadio: a deterministic platform adapter for the mobile
//! owner tests. Every request is recorded; a responder answers it at once
//! or holds it for the test to answer (or never answer) later.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::Value;
use ubm_desktop::{
    CharacteristicSnapshot, DescriptorSnapshot, ObservedDelivery, PropertyFlags, ServiceSnapshot,
};
use ubm_mobile::{
    AdapterAuthorization, AdapterAvailability, AdapterPower, AdapterSnapshot, HostOptions,
    MobileHost, MobilePlatform, MobileSession, PlatformRadio, RadioCompletion, RadioRequest,
    RequestKind, WakeSink,
};

pub const SCAN_EXPIRY_MS: u64 = 20;

/// Use with a paused Tokio clock. Freeze the budget through admission, even on a busy runner. Only the
/// synchronous radio submit may cross the deadline. Yielding here instead
/// would let the central abandon the request before the radio reports success
/// and bypass the mobile host's post-acquisition compensation path.
pub fn expire_scan_during_submit() {
    tokio::time::resume();
    std::thread::sleep(Duration::from_millis(SCAN_EXPIRY_MS + 1));
    tokio::time::pause();
}

pub const HR_SERVICE: &str = "0000180d-0000-1000-8000-00805f9b34fb";
pub const HR_MEASUREMENT: &str = "00002a37-0000-1000-8000-00805f9b34fb";
pub const CCCD: &str = "00002902-0000-1000-8000-00805f9b34fb";
pub const POLAR: &str = "A0:9E:1A:00:00:01";

#[expect(
    clippy::large_enum_variant,
    reason = "the scripted radio test fixture intentionally mirrors production completion values without allocation"
)]
pub enum Reply {
    Now(RadioCompletion),
    Hold,
}

type Responder = Box<dyn FnMut(&RadioRequest) -> Reply + Send>;

pub struct Scripted {
    ordered_owner: ubm_mobile::OrderedAdmissionOwner,
    pub subrate_available: AtomicBool,
    pub requests: Mutex<Vec<RadioRequest>>,
    pub cancels: Mutex<Vec<u64>>,
    pub held: Mutex<HashMap<u64, RadioRequest>>,
    host: OnceLock<Weak<MobileHost>>,
    responder: Mutex<Responder>,
}

impl Scripted {
    pub fn new(responder: Responder) -> Arc<Self> {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        let serial = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            ordered_owner: ubm_mobile::OrderedAdmissionOwner::negotiate(
                1,
                &format!("12345678-1234-4abc-8def-{serial:012x}"),
            )
            .unwrap(),
            subrate_available: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
            cancels: Mutex::new(Vec::new()),
            held: Mutex::new(HashMap::new()),
            host: OnceLock::new(),
            responder: Mutex::new(responder),
        })
    }

    pub fn polar() -> Arc<Self> {
        Self::new(Box::new(polar_responder))
    }

    pub fn set_responder(&self, responder: Responder) {
        *self.responder.lock().unwrap() = responder;
    }

    pub fn bind_host(&self, host: &Arc<MobileHost>) {
        assert!(self.host.set(Arc::downgrade(host)).is_ok());
    }

    pub fn kinds(&self) -> Vec<RequestKind> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(RadioRequest::kind)
            .collect()
    }

    pub fn count(&self, kind: RequestKind) -> usize {
        self.kinds().into_iter().filter(|k| *k == kind).count()
    }

    pub fn held_of(&self, kind: RequestKind) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .held
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, request)| request.kind() == kind)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn answer(&self, id: u64, completion: RadioCompletion) -> ubm_mobile::CompletionStatus {
        self.held.lock().unwrap().remove(&id);
        self.host().complete(id, completion)
    }

    fn host(&self) -> Arc<MobileHost> {
        self.host
            .get()
            .and_then(Weak::upgrade)
            .expect("the test host remains alive while scripted work runs")
    }
}

impl PlatformRadio for Scripted {
    fn ordered_admission_owner(&self) -> Option<ubm_mobile::OrderedAdmissionOwner> {
        Some(self.ordered_owner)
    }
    fn connection_subrate_available(&self) -> bool {
        self.subrate_available.load(Ordering::SeqCst)
    }
    fn submit(&self, request: RadioRequest) {
        self.requests.lock().unwrap().push(request.clone());
        let reply = (self.responder.lock().unwrap())(&request);
        match reply {
            Reply::Now(completion) => {
                self.host().complete(request.id(), completion);
            }
            Reply::Hold => {
                self.held.lock().unwrap().insert(request.id(), request);
            }
        }
    }

    fn cancel(&self, request_id: u64) {
        self.cancels.lock().unwrap().push(request_id);
    }
}

pub fn adapter_on() -> AdapterSnapshot {
    AdapterSnapshot {
        availability: AdapterAvailability::Available,
        authorization: AdapterAuthorization::Granted,
        power: AdapterPower::On,
        safe_reason: None,
    }
}

pub fn polar_services() -> Vec<ServiceSnapshot> {
    vec![ServiceSnapshot {
        primary: None,
        included_services: None,
        uuid: HR_SERVICE.to_owned(),
        occurrence: 0,
        characteristics: vec![CharacteristicSnapshot {
            uuid: HR_MEASUREMENT.to_owned(),
            occurrence: 0,
            properties: PropertyFlags {
                read: false,
                write: false,
                write_without_response: false,
                notify: true,
                indicate: false,
            },
            descriptors: vec![DescriptorSnapshot {
                uuid: CCCD.to_owned(),
                occurrence: 0,
            }],
        }],
        access: std::default::Default::default(),
    }]
}

pub fn polar_responder(request: &RadioRequest) -> Reply {
    Reply::Now(match request {
        RadioRequest::AdapterState { .. } => RadioCompletion::Adapter(adapter_on()),
        RadioRequest::Discover { .. } => RadioCompletion::Discovered(polar_services()),
        RadioRequest::Read { .. } => RadioCompletion::Read {
            value: vec![0x42],
            provenance: ubm_mobile::ReadProvenance::ReadResponse,
        },
        RadioRequest::ReadDescriptor { .. } => RadioCompletion::Bytes(vec![0x42]),
        RadioRequest::EnableNotifications { requested, .. } => {
            RadioCompletion::NotifyEnabled(match requested {
                Some(ubm_desktop::DeliveryMode::Indication) => ObservedDelivery::Indication,
                _ => ObservedDelivery::Notification,
            })
        }
        RadioRequest::ReadMtu { .. } => RadioCompletion::Mtu(Some(247)),
        RadioRequest::ReadWriteLimits { .. } => {
            RadioCompletion::WriteLimits(ubm_mobile::WriteLimits {
                with_response: 512,
                without_response: 244,
            })
        }
        RadioRequest::ReadWriteReadiness { .. } => RadioCompletion::Ready(true),
        RadioRequest::RequestMtu { mtu, .. } => RadioCompletion::Mtu(Some(*mtu)),
        RadioRequest::ReadRssi { .. } => RadioCompletion::Rssi(-61),
        RadioRequest::ResolvePeer { .. } => RadioCompletion::ResolvedPeer(None),
        RadioRequest::ConnectedPeers { .. } => {
            RadioCompletion::ConnectedPeers(vec![ubm_mobile::ConnectedPeer {
                peer_id: POLAR.into(),
                name: Some("system LE peer".into()),
            }])
        }
        RadioRequest::Close { .. } => RadioCompletion::Closed(Vec::new()),
        _ => RadioCompletion::Unit,
    })
}

#[derive(Default)]
pub struct Wakes {
    pub panic_next: std::sync::atomic::AtomicBool,
    pub count: AtomicU64,
    pub per_session: Mutex<HashMap<u64, u64>>,
}

impl WakeSink for Wakes {
    fn wake(&self, session_id: u64) {
        assert!(
            !self.panic_next.swap(false, Ordering::SeqCst),
            "injected wake failure"
        );
        self.count.fetch_add(1, Ordering::SeqCst);
        *self
            .per_session
            .lock()
            .unwrap()
            .entry(session_id)
            .or_default() += 1;
    }
}

pub async fn open(
    radio: &Arc<Scripted>,
    platform: MobilePlatform,
) -> (Arc<MobileHost>, Arc<Wakes>) {
    let wakes = Arc::new(Wakes::default());
    let host = Arc::new(
        MobileHost::open(
            Arc::clone(radio) as Arc<dyn PlatformRadio>,
            Arc::clone(&wakes) as Arc<dyn WakeSink>,
            HostOptions {
                platform,
                owner: "ubm-mobile-test".to_owned(),
                adapter_label: "scripted-adapter".to_owned(),
            },
            tokio::runtime::Handle::current(),
        )
        .await
        .expect("host opens"),
    );
    radio.bind_host(&host);
    (host, wakes)
}

pub fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("envelope is JSON")
}

/// The `value` of a success envelope; panics with the envelope otherwise.
pub fn ok(text: &str) -> Value {
    let envelope = parse(text);
    assert_eq!(
        envelope["ok"],
        Value::Bool(true),
        "expected success: {text}"
    );
    envelope["value"].clone()
}

/// The failure envelope (`error` + `commit`); panics on success.
pub fn failure(text: &str) -> (Value, Value) {
    let envelope = parse(text);
    assert_eq!(
        envelope["ok"],
        Value::Bool(false),
        "expected failure: {text}"
    );
    (envelope["error"].clone(), envelope["commit"].clone())
}

/// Drain until `done(all records so far)` holds, or fail after 3 s.
pub async fn drain_until(session: &MobileSession, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let mut records = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let batch = parse(&session.drain(256, 65536));
        records.extend(batch["records"].as_array().cloned().unwrap_or_default());
        if done(&records) {
            return records;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "drain condition not met; records: {records:#?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub fn of_type<'a>(records: &'a [Value], t: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["t"] == t).collect()
}

pub fn selector() -> Value {
    serde_json::json!({
        "serviceUuid": "180D",
        "serviceOccurrence": 0,
        "characteristicUuid": "2A37",
        "characteristicOccurrence": 0
    })
}

/// What a wire client does (finding 109): every invoke that carries an
/// operation identity gets the session's next `admission`, assigned in send
/// order (allocation and the synchronous `invoke` happen under one lock);
/// `op.cancel` names its target's admission. A cancel for an id not invoked
/// yet reserves the admission that id's invoke will then carry. Args that
/// already carry an `admission` pass unchanged; `scan.stop`'s `operationId`
/// names a scan membership, not an operation.
pub async fn call(session: &MobileSession, op: &str, args: &str) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let mut clients = clients().lock().unwrap();
        let text = with_admission(&mut clients, session, op, args);
        session.invoke(
            op,
            &text,
            Box::new(move |envelope| {
                let _ = tx.send(envelope);
            }),
        );
    }
    rx.await.expect("the owner answers every invoke")
}

/// The args text [`call`] would send (sequential callers only).
pub fn admitted_args(session: &MobileSession, op: &str, args: &str) -> String {
    with_admission(&mut clients().lock().unwrap(), session, op, args)
}

type Clients = HashMap<usize, (u64, HashMap<String, u64>)>;

fn clients() -> &'static Mutex<Clients> {
    static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}

fn with_admission(clients: &mut Clients, session: &MobileSession, op: &str, args: &str) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(args) else {
        return args.to_owned();
    };
    if op == "scan.stop" || map.contains_key("admission") {
        return args.to_owned();
    }
    let Some(id) = map
        .get("operationId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return args.to_owned();
    };
    let (next, admissions) = clients.entry(session.instance_key()).or_default();
    let admission = *admissions.entry(id).or_insert_with(|| {
        *next += 1;
        *next
    });
    map.insert("admission".to_owned(), Value::from(admission));
    Value::Object(map).to_string()
}

/// Observe the same native ingress independently of a sealed or quota-limited
/// consumer, retaining its actual per-value receipt for exact loss accounting.
pub async fn observing_hr_session(host: &MobileHost, consumer: &str) -> MobileSession {
    let session = host.open_session(consumer).expect("audit session");
    ok(&call(
        &session,
        "connection.connect",
        &serde_json::json!({
            "peerId": POLAR, "lease": "lease-1", "operationId": "audit-connect"
        })
        .to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.discover",
        &serde_json::json!({
            "peerId": POLAR, "lease": "lease-1", "operationId": "audit-discover"
        })
        .to_string(),
    )
    .await);
    ok(&call(
        &session,
        "gatt.subscribe",
        &serde_json::json!({
            "peerId": POLAR, "selector": selector(), "consumer": consumer,
            "deliveryMode": "require-notification", "operationId": "audit-subscribe"
        })
        .to_string(),
    )
    .await);
    session
}

/// Loss counters count the encoded value body, without its outbox ordinal.
/// Fanout shares ingress receipts; only the consumer identity differs.
pub fn notification_body_bytes(record: &Value, target_consumer: &str) -> u64 {
    assert_eq!(record["t"], "value");
    assert_eq!(record["receipt"]["origin"], "native");
    let mut body = record.as_object().expect("notification object").clone();
    body.remove("ordinal");
    body.insert("consumer".into(), Value::from(target_consumer));
    u64::try_from(Value::Object(body).to_string().len()).expect("bounded notification size")
}

/// Run a recording test in a child so process-wide cached journal owners close
/// before the parent removes its test directory, including on Windows.
#[allow(dead_code)]
pub fn recording_test_directory(test_name: &str) -> Option<std::path::PathBuf> {
    const DIRECTORY: &str = "UBM_ISOLATED_RECORDING_TEST_DIRECTORY";
    if let Some(path) = std::env::var_os(DIRECTORY) {
        return Some(path.into());
    }
    // Fully qualified libtest names contain `::`, which is not a portable path.
    let directory_name = test_name.replace("::", "-");
    let directory = std::env::temp_dir().join(format!(
        "ubm-isolated-{}-{directory_name}",
        std::process::id()
    ));
    std::fs::create_dir(&directory).expect("create isolated recording directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("make isolated recording directory private");
    }
    let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", test_name, "--nocapture"])
        .env(DIRECTORY, &directory)
        .status()
        .expect("start isolated recording test");
    assert!(
        status.success(),
        "isolated recording test {test_name} failed: {status}"
    );
    std::fs::remove_dir_all(directory).expect("remove closed recording test directory");
    None
}
