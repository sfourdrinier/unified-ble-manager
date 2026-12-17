//! Rust client for the Android UBM process owner. Construct the host from the
//! VM's application class loader, then open a client on any thread. All
//! commands and native drains run on workers. Polling only takes ready data.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError, Weak};
use std::thread;

use base64::Engine as _;
use jni::errors::Result as JniResult;
use jni::objects::{Global, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jlong};
use jni::{Env, EnvUnowned, JavaVM, jni_sig};
use serde_json::{Value, json};

const OPEN: i64 = -1;
const CLOSE: i64 = -2;
const DRAIN: i64 = 0;
const MAX_REQUESTS: usize = 16;
const REQUEST_BITS: u32 = 32;
const REQUEST_MASK: i64 = (1_i64 << REQUEST_BITS) - 1;
const MAX_CLIENT_ID: i64 = (1_i64 << (53 - REQUEST_BITS)) - 1;
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_GATT_VALUE_BYTES: usize = 512 * 1024;

#[derive(Clone)]
pub struct AndroidHost {
    vm: JavaVM,
    application: Arc<Global<JObject<'static>>>,
    bridge: Arc<Global<JClass<'static>>>,
}

impl AndroidHost {
    /// Call from a Java native holding the application's class loader.
    pub fn new(env: &mut Env<'_>, application: &JObject<'_>) -> JniResult<Self> {
        let bridge = env.find_class(jni::jni_str!("com/ubm/core/AndroidBleSession"))?;
        Ok(Self {
            vm: env.get_java_vm()?,
            application: Arc::new(env.new_global_ref(application)?),
            bridge: Arc::new(env.new_global_ref(&bridge)?),
        })
    }

    pub fn open(&self) -> std::io::Result<Client> {
        self.open_with_metadata(MetadataFormat::Structured)
    }

    pub fn open_with_metadata(&self, format: MetadataFormat) -> std::io::Result<Client> {
        let id = NEXT_CLIENT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                (id <= MAX_CLIENT_ID).then_some(id + 1)
            })
            .map_err(|_| std::io::Error::other("Android BLE client identity exhausted"))?;
        let (sender, receiver) = sync_channel(MAX_REQUESTS + 3);
        let shared = Arc::new(Shared {
            sender,
            state: Mutex::new(State::default()),
            format,
        });
        lock(registry()).insert(id, Arc::downgrade(&shared));
        let host = self.clone();
        if let Err(error) = thread::Builder::new()
            .name("ubm-android-client".into())
            .spawn(move || {
                let result = host.run(id, receiver);
                if let Err(error) = result {
                    record_failure(
                        id,
                        OPEN,
                        "platform.failure",
                        "session.open",
                        &error.to_string(),
                    );
                }
            })
        {
            lock(registry()).remove(&id);
            return Err(error);
        }
        Ok(Client { id, shared })
    }

    fn run(&self, id: i64, receiver: Receiver<Command>) -> JniResult<()> {
        self.vm.attach_current_thread(|env| {
            if client_state(id).is_none() {
                return Ok(());
            }
            let bridge = env.new_object(
                &**self.bridge,
                jni_sig!("(Landroid/content/Context;J)V"),
                &[JValue::Object(self.application.as_obj()), JValue::Long(id)],
            )?;
            call(env, &bridge, "open", jni_sig!("()V"), &[])?;
            for command in receiver {
                if client_state(id).is_none() {
                    break;
                }
                let (request, operation) = command.identity();
                let arguments = match command.prepare() {
                    Ok(arguments) => arguments,
                    Err(detail) => {
                        record_failure(id, request, "argument.invalid", &operation, detail);
                        continue;
                    }
                };
                let result = env.with_local_frame(8, |env| match arguments {
                    Some(arguments) => {
                        let op = env.new_string(&operation)?;
                        let args = env.new_string(arguments)?;
                        call(
                            env,
                            &bridge,
                            "invoke",
                            jni_sig!("(JLjava/lang/String;Ljava/lang/String;)V"),
                            &[
                                JValue::Long(request),
                                JValue::Object(&op),
                                JValue::Object(&args),
                            ],
                        )
                    }
                    None if request == DRAIN => call(env, &bridge, "drain", jni_sig!("()V"), &[]),
                    None => call(env, &bridge, "close", jni_sig!("()V"), &[]),
                });
                if let Err(error) = result {
                    if env.exception_check() {
                        env.exception_describe();
                        env.exception_clear();
                    }
                    record_failure(
                        id,
                        request,
                        "platform.failure",
                        &operation,
                        &error.to_string(),
                    );
                }
            }
            call(env, &bridge, "abandon", jni_sig!("()V"), &[])?;
            Ok(())
        })
    }
}

fn call(
    env: &mut Env<'_>,
    bridge: &JObject<'_>,
    name: &str,
    signature: jni::signature::MethodSignature<'_, '_>,
    arguments: &[JValue<'_>],
) -> JniResult<()> {
    env.call_method(
        bridge,
        jni::strings::JNIString::from(name),
        signature,
        arguments,
    )?
    .v()
}

enum Arguments {
    Structured(Value),
    Json(String),
}

enum Command {
    Invoke {
        id: i64,
        operation: String,
        arguments: Arguments,
        cancellable: bool,
        value: Option<Vec<u8>>,
    },
    Drain,
    Close,
}

impl Command {
    fn identity(&self) -> (i64, String) {
        match self {
            Self::Invoke { id, operation, .. } => (*id, operation.clone()),
            Self::Drain => (DRAIN, "session.drain".into()),
            Self::Close => (CLOSE, "session.close".into()),
        }
    }

    fn prepare(self) -> Result<Option<String>, &'static str> {
        let Self::Invoke {
            id,
            operation,
            arguments,
            cancellable,
            value,
            ..
        } = self
        else {
            return Ok(None);
        };
        let mut arguments = match arguments {
            Arguments::Structured(value) => value,
            Arguments::Json(text) => {
                serde_json::from_str(&text).map_err(|_| "Malformed operation arguments")?
            }
        };
        let fields = arguments
            .as_object_mut()
            .ok_or("Operation arguments must be an object")?;
        // The stop operation addresses a scan membership returned by the
        // owner. Only the locally constructed cancel command may supply an
        // operation admission. The companion UI can otherwise wait until the
        // user responds, so it always needs a ticket teardown can cancel.
        if operation != "op.cancel"
            && (fields.contains_key("admission")
                || (operation != "scan.stop" && fields.contains_key("operationId")))
        {
            return Err("The session supplies operation identity");
        }
        if cancellable || operation == "companion.associate" {
            if operation == "scan.stop" {
                return Err("A scan stop takes the membership from scan.start");
            }
            fields.insert("operationId".into(), Value::String(operation_id(id)));
            fields.insert("admission".into(), Value::from(id & REQUEST_MASK));
        }
        if fields.contains_key("valueB64") {
            return Err("Pass the write payload as bytes");
        }
        if let Some(bytes) = value {
            fields.insert(
                "valueB64".into(),
                Value::String(base64::engine::general_purpose::STANDARD.encode(bytes)),
            );
        }
        let text = arguments.to_string();
        if text.len() > MAX_INPUT_BYTES {
            return Err("Operation arguments exceed the mobile wire limit");
        }
        Ok(Some(text))
    }
}

pub struct Client {
    id: i64,
    shared: Arc<Shared>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AdmissionError {
    Inactive,
    Busy,
    InputTooLarge,
    InvalidArguments,
    IdentityExhausted,
}

#[derive(Clone, Copy)]
pub enum MetadataFormat {
    Structured,
    Json,
}

#[derive(Debug, PartialEq)]
pub enum Metadata {
    Structured(Value),
    Json(String),
}

impl Metadata {
    fn new(value: Value, format: MetadataFormat) -> Self {
        match format {
            MetadataFormat::Structured => Self::Structured(value),
            MetadataFormat::Json => Self::Json(value.to_string()),
        }
    }

    fn ready_json_bytes(&self) -> usize {
        match self {
            Self::Structured(_) => 0,
            Self::Json(text) => text.len(),
        }
    }
}

/// Notification bytes and their accompanying platform evidence.
#[derive(Debug, PartialEq)]
pub struct Event {
    pub record_type: String,
    pub fields: Metadata,
    pub value: Option<Vec<u8>>,
    pub advertisement: Option<AdvertisementBytes>,
}

#[derive(Debug, Default, PartialEq)]
pub struct AdvertisementBytes {
    pub raw_record: Option<Vec<u8>>,
    pub manufacturer_data: Vec<(u16, Vec<u8>)>,
    pub service_data: Vec<(String, Vec<u8>)>,
}

impl AdvertisementBytes {
    fn ready_bytes(&self) -> usize {
        self.raw_record.as_ref().map_or(0, Vec::len)
            + self
                .manufacturer_data
                .iter()
                .map(|(_, bytes)| bytes.len())
                .sum::<usize>()
            + self
                .service_data
                .iter()
                .map(|(uuid, bytes)| uuid.len() + bytes.len())
                .sum::<usize>()
    }
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Opened(Metadata),
    OpenFailed(Metadata),
    Reply {
        id: i64,
        envelope: Metadata,
        value: Option<Vec<u8>>,
    },
    Event(Event),
    Error(Metadata),
    Closed,
}

impl Message {
    fn ready_bytes(&self) -> usize {
        match self {
            Self::Opened(fields) | Self::OpenFailed(fields) | Self::Error(fields) => {
                fields.ready_json_bytes()
            }
            Self::Reply {
                envelope, value, ..
            } => envelope.ready_json_bytes() + value.as_ref().map_or(0, Vec::len),
            Self::Event(event) => {
                event.fields.ready_json_bytes()
                    + event.value.as_ref().map_or(0, Vec::len)
                    + event
                        .advertisement
                        .as_ref()
                        .map_or(0, AdvertisementBytes::ready_bytes)
            }
            Self::Closed => 0,
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Opening,
    Open,
    Closing,
    Closed,
}

struct Shared {
    sender: SyncSender<Command>,
    format: MetadataFormat,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    phase: Phase,
    next: i64,
    outstanding: usize,
    pending: HashSet<i64>,
    wake: bool,
    draining: bool,
    drain_failed: bool,
    close_released: bool,
    control_lost: u64,
    queued_drain_items: usize,
    messages: VecDeque<Ready>,
}

struct Ready {
    message: Message,
    from_drain: bool,
    bytes: usize,
}

impl State {
    fn push(&mut self, message: Message, from_drain: bool) {
        self.queued_drain_items += usize::from(from_drain);
        let bytes = message.ready_bytes();
        self.messages.push_back(Ready {
            message,
            from_drain,
            bytes,
        });
    }
}

impl Client {
    /// Submit structured operation arguments. Serialization runs on the transport worker.
    pub fn invoke(&self, operation: &str, arguments: Value) -> Result<i64, AdmissionError> {
        self.invoke_inner(operation, Arguments::Structured(arguments), false, None)
    }

    /// Invoke an operation whose contract accepts cancellation. The client
    /// allocates its own admission identity, fenced to this session.
    pub fn invoke_cancellable(
        &self,
        operation: &str,
        arguments: Value,
        value: Option<Vec<u8>>,
    ) -> Result<i64, AdmissionError> {
        self.invoke_inner(operation, Arguments::Structured(arguments), true, value)
    }

    /// Submit already-encoded control metadata. The worker adds cancellation
    /// identity or write bytes and reports invalid arguments through the reply.
    pub fn invoke_json(
        &self,
        operation: &str,
        arguments: String,
        cancellable: bool,
        value: Option<Vec<u8>>,
    ) -> Result<i64, AdmissionError> {
        if arguments.len() > MAX_INPUT_BYTES {
            return Err(AdmissionError::InputTooLarge);
        }
        self.invoke_inner(operation, Arguments::Json(arguments), cancellable, value)
    }

    fn invoke_inner(
        &self,
        operation: &str,
        arguments: Arguments,
        cancellable: bool,
        value: Option<Vec<u8>>,
    ) -> Result<i64, AdmissionError> {
        if operation.len() > 128
            || value
                .as_ref()
                .is_some_and(|bytes| bytes.len() > MAX_GATT_VALUE_BYTES)
        {
            return Err(AdmissionError::InputTooLarge);
        }
        if matches!(operation, "native.consumer" | "op.cancel") {
            return Err(AdmissionError::InvalidArguments);
        }
        self.submit(false, |id| Command::Invoke {
            id,
            operation: operation.into(),
            arguments,
            cancellable,
            value,
        })
    }

    /// Request cancellation of a cancellable operation from this client.
    /// The target's own reply reports its final result. Reserve one slot for
    /// cancellation even when ordinary requests exhaust their quota.
    pub fn cancel(&self, target: i64) -> Result<i64, AdmissionError> {
        let sequence = target & REQUEST_MASK;
        if target >> REQUEST_BITS != self.id
            || sequence == 0
            || sequence > lock(&self.shared.state).next
        {
            return Err(AdmissionError::InvalidArguments);
        }
        self.submit(true, |id| Command::Invoke {
            id,
            operation: "op.cancel".into(),
            arguments: Arguments::Structured(
                json!({"operationId": operation_id(target), "admission": sequence}),
            ),
            cancellable: false,
            value: None,
        })
    }

    fn submit(
        &self,
        cancellation: bool,
        command: impl FnOnce(i64) -> Command,
    ) -> Result<i64, AdmissionError> {
        let mut state = lock(&self.shared.state);
        if state.phase != Phase::Open {
            return Err(AdmissionError::Inactive);
        }
        if state.outstanding >= MAX_REQUESTS + usize::from(cancellation) {
            return Err(AdmissionError::Busy);
        }
        let sequence = state.next + 1;
        if sequence > REQUEST_MASK {
            return Err(AdmissionError::IdentityExhausted);
        }
        let id = (self.id << REQUEST_BITS) | sequence;
        self.shared
            .sender
            .try_send(command(id))
            .map_err(|_| AdmissionError::Inactive)?;
        state.next = sequence;
        state.outstanding += 1;
        state.pending.insert(id);
        Ok(id)
    }

    /// Request release immediately, including cancellation of pending native
    /// operations. The final close notification follows their ready results.
    pub fn close(&self) -> Result<(), AdmissionError> {
        let mut state = lock(&self.shared.state);
        match state.phase {
            Phase::Open => {
                self.shared
                    .sender
                    .try_send(Command::Close)
                    .map_err(|_| AdmissionError::Inactive)?;
                state.phase = Phase::Closing;
                Ok(())
            }
            Phase::Closing | Phase::Closed => Ok(()),
            Phase::Opening => Err(AdmissionError::Inactive),
        }
    }

    pub fn poll(&self, limit: usize) -> Vec<Message> {
        self.poll_with_budget(limit, usize::MAX)
    }

    /// Poll FIFO by bridge delivery order. Budget counts binary payloads and
    /// worker-projected JSON. An oversized first item still makes progress.
    pub fn poll_with_budget(&self, limit: usize, max_ready_bytes: usize) -> Vec<Message> {
        let mut state = match self.shared.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Vec::new(),
        };
        let mut out = Vec::new();
        let mut bytes = 0usize;
        while out.len() < limit {
            let Some(item) = state.messages.front() else {
                break;
            };
            if !out.is_empty() && bytes.saturating_add(item.bytes) > max_ready_bytes {
                break;
            }
            let item = state
                .messages
                .pop_front()
                .expect("front exists under the same lock");
            state.outstanding -= usize::from(matches!(item.message, Message::Reply { .. }));
            state.queued_drain_items -= usize::from(item.from_drain);
            bytes = bytes.saturating_add(item.bytes);
            out.push(item.message);
        }
        self.shared.advance(&mut state);
        out
    }
}

impl Shared {
    fn advance(&self, state: &mut State) {
        if state.phase == Phase::Closing
            && state.close_released
            && state.pending.is_empty()
            && !state.draining
        {
            state.phase = Phase::Closed;
            state.push(Message::Closed, false);
        } else if state.phase == Phase::Open
            && !state.drain_failed
            && state.wake
            && !state.draining
            && state.queued_drain_items == 0
            && self.sender.try_send(Command::Drain).is_ok()
        {
            state.draining = true;
            state.wake = false;
        }
    }

    fn wake(&self) {
        let mut state = lock(&self.state);
        state.wake = true;
        self.advance(&mut state);
    }
}

fn operation_id(id: i64) -> String {
    format!("android-rust:{id}")
}

impl Drop for Client {
    fn drop(&mut self) {
        lock(registry()).remove(&self.id);
        // Dropping the channel sender makes the worker transfer unfinished
        // close to the process owner, including a still-opening session.
    }
}

static NEXT_CLIENT: AtomicI64 = AtomicI64::new(1);
type Registry = Mutex<HashMap<i64, Weak<Shared>>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn client_state(id: i64) -> Option<Arc<Shared>> {
    lock(registry()).get(&id).and_then(Weak::upgrade)
}

fn event(mut fields: Value, format: MetadataFormat) -> Message {
    let Some(kind) = fields["t"].as_str().map(str::to_owned) else {
        return Message::Error(Metadata::new(
            failure(
                "protocol.malformed",
                "session.drain",
                "Native event is missing its record type",
            ),
            format,
        ));
    };
    match event_bytes(&mut fields, &kind) {
        Ok((value, advertisement)) => Message::Event(Event {
            record_type: kind,
            fields: Metadata::new(fields, format),
            value,
            advertisement,
        }),
        Err(detail) => Message::Error(Metadata::new(
            failure("protocol.malformed", "session.drain", detail),
            format,
        )),
    }
}

type EventBytes = (Option<Vec<u8>>, Option<AdvertisementBytes>);

fn event_bytes(fields: &mut Value, kind: &str) -> Result<EventBytes, &'static str> {
    let value = take_bytes(fields)?;
    if kind != "adv" {
        return Ok((value, None));
    }
    let fields = fields
        .as_object_mut()
        .ok_or("Advertisement must be an object")?;
    let raw_record = decode_optional_bytes(fields.remove("rawRecordB64"))?;
    let manufacturer_data =
        decode_advertisement_items(fields.remove("manufacturerData"), |entry| {
            entry["companyId"]
                .as_u64()
                .and_then(|id| u16::try_from(id).ok())
        })?;
    let service_data = decode_advertisement_items(fields.remove("serviceData"), |entry| {
        entry["uuid"].as_str().map(str::to_owned)
    })?;
    Ok((
        value,
        Some(AdvertisementBytes {
            raw_record,
            manufacturer_data,
            service_data,
        }),
    ))
}

fn decode_advertisement_items<K>(
    value: Option<Value>,
    key: impl Fn(&Value) -> Option<K>,
) -> Result<Vec<(K, Vec<u8>)>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|mut item| {
                let id = key(&item).ok_or("Invalid advertisement payload identity")?;
                let payload = item
                    .as_object_mut()
                    .and_then(|item| item.remove("payloadB64"));
                let bytes =
                    decode_optional_bytes(payload)?.ok_or("Missing advertisement payload")?;
                Ok((id, bytes))
            })
            .collect(),
        _ => Err("Invalid advertisement payload list"),
    }
}

fn take_bytes(fields: &mut Value) -> Result<Option<Vec<u8>>, &'static str> {
    decode_optional_bytes(
        fields
            .as_object_mut()
            .and_then(|fields| fields.remove("valueB64")),
    )
}

fn decode_optional_bytes(payload: Option<Value>) -> Result<Option<Vec<u8>>, &'static str> {
    payload
        .filter(|value| !value.is_null())
        .map(|value| {
            let text = value.as_str().ok_or("Non-text native wire payload")?;
            base64::engine::general_purpose::STANDARD
                .decode(text)
                .map_err(|_| "Invalid native wire payload")
        })
        .transpose()
}

fn deliver(shared: &Shared, request: i64, mut payload: Value, refused: bool) {
    let format = shared.format;
    let project = |value| Metadata::new(value, format);
    if request == DRAIN {
        let records = if refused {
            Err(payload)
        } else if let Some(records) = payload
            .get_mut("records")
            .and_then(|value| value.as_array_mut())
            .map(std::mem::take)
        {
            Ok((
                records
                    .into_iter()
                    .map(|record| event(record, format))
                    .collect::<Vec<_>>(),
                payload["controlLost"].as_u64().unwrap_or_default(),
                payload["more"] == true,
            ))
        } else {
            Err(failure(
                "protocol.malformed",
                "session.drain",
                &payload.to_string(),
            ))
        };
        let records = records.map_err(project);
        let mut state = lock(&shared.state);
        state.draining = false;
        match records {
            Ok((records, control_lost, more)) => {
                if control_lost > state.control_lost {
                    let count = control_lost - state.control_lost;
                    state.control_lost = control_lost;
                    state.push(
                        Message::Error(project(failure(
                            "stream.overflow",
                            "session.drain",
                            &format!(
                                "Native control records lost since the previous drain: {count}"
                            ),
                        ))),
                        true,
                    );
                }
                for record in records {
                    state.push(record, true);
                }
                state.wake |= more;
            }
            Err(error) => {
                // Dequeuing may already have occurred. Stop this drain path
                // and surface the failure so the caller closes/reopens it.
                state.drain_failed = true;
                state.push(Message::Error(error), true);
                if state.phase == Phase::Open && shared.sender.try_send(Command::Close).is_ok() {
                    state.phase = Phase::Closing;
                }
            }
        }
        shared.advance(&mut state);
        return;
    }

    let message = match request {
        OPEN if refused => Some(Message::OpenFailed(project(payload))),
        OPEN => Some(Message::Opened(project(payload))),
        CLOSE if refused => Some(Message::Error(project(payload))),
        CLOSE => None,
        id => {
            let bytes = payload
                .get_mut("value")
                .map(take_bytes)
                .transpose()
                .map(Option::flatten);
            let (envelope, value) = match bytes {
                Ok(value) => (project(payload), value),
                Err(detail) => (
                    project(failure("protocol.malformed", "native.reply", detail)),
                    None,
                ),
            };
            Some(Message::Reply {
                id,
                envelope,
                value,
            })
        }
    };
    let mut state = lock(&shared.state);
    match request {
        OPEN => state.phase = if refused { Phase::Closed } else { Phase::Open },
        CLOSE if refused => state.phase = Phase::Open,
        CLOSE => state.close_released = true,
        id => {
            if !state.pending.remove(&id) {
                eprintln!(
                    "UBM Android BLE unexpected duplicate or unknown completion for request {id}"
                );
                return;
            }
        }
    }
    if let Some(message) = message {
        state.push(message, false);
    }
    shared.advance(&mut state);
}

fn failure(code: &str, operation: &str, detail: &str) -> Value {
    let domain = if code == "platform.failure" {
        "platform"
    } else {
        "core"
    };
    json!({"ok": false, "error": {"code": code, "domain": domain, "operation": operation, "detail": detail}})
}

fn record_failure(client: i64, request: i64, code: &str, operation: &str, detail: &str) {
    if let Some(shared) = client_state(client) {
        deliver(&shared, request, failure(code, operation, detail), true);
    } else {
        eprintln!("UBM Android BLE {operation}: {detail}");
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_com_ubm_core_AndroidBleSession_nativeWake(
    _env: EnvUnowned<'_>,
    _this: JObject<'_>,
    client: jlong,
) {
    if let Some(shared) = client_state(client) {
        shared.wake();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_com_ubm_core_AndroidBleSession_nativeReply<'caller>(
    mut unowned: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    client: jlong,
    request: jlong,
    json: JString<'caller>,
    refused: jboolean,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            if let Some(shared) = client_state(client) {
                let text = match json.try_to_string(env) {
                    Ok(text) => text,
                    Err(error) => {
                        deliver(
                            &shared,
                            request,
                            failure("protocol.malformed", "native.reply", &error.to_string()),
                            true,
                        );
                        return Err(error);
                    }
                };
                match serde_json::from_str(&text) {
                    Ok(payload) => deliver(&shared, request, payload, refused),
                    Err(error) => deliver(
                        &shared,
                        request,
                        failure("protocol.malformed", "native.reply", &error.to_string()),
                        true,
                    ),
                }
            }
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: i64, format: MetadataFormat) -> (Client, Receiver<Command>) {
        let (sender, receiver) = sync_channel(MAX_REQUESTS + 3);
        let shared = Arc::new(Shared {
            sender,
            format,
            state: Mutex::new(State {
                phase: Phase::Open,
                ..State::default()
            }),
        });
        (Client { id, shared }, receiver)
    }

    #[test]
    fn wakes_drain_before_the_first_poll_and_bound_the_batch() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        client.shared.wake();
        client.shared.wake();
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
        assert!(receiver.try_recv().is_err());
        deliver(
            &client.shared,
            DRAIN,
            json!({"more":true,"records":[
                {"t":"value","ordinal":"1","valueB64":"AID/","provenance":"radio"},
                {"t":"peer-source-loss","ordinal":"2"},
                {"t":"stream-end","ordinal":"3"}
            ]}),
            false,
        );
        assert!(receiver.try_recv().is_err());
        let mut messages = client.poll(1);
        let Some(Message::Event(event)) = messages.pop() else {
            panic!("expected first event")
        };
        assert_eq!(event.value, Some(vec![0, 128, 255]));
        assert_eq!(event.record_type, "value");
        let Metadata::Structured(fields) = event.fields else {
            panic!("expected structured metadata")
        };
        assert_eq!(fields["provenance"], "radio");
        assert!(fields.get("valueB64").is_none());
        assert!(receiver.try_recv().is_err());
        let events = client.poll(2);
        for (message, ordinal) in events.iter().zip(["2", "3"]) {
            let Message::Event(Event {
                fields: Metadata::Structured(fields),
                ..
            }) = message
            else {
                panic!("expected event");
            };
            assert_eq!(fields["ordinal"], ordinal);
        }
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
    }

    #[test]
    fn a_ready_terminal_cannot_be_starved_by_control_replies() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        client.shared.wake();
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
        deliver(
            &client.shared,
            DRAIN,
            json!({"more":false,"records":[{"t":"stream-end"}]}),
            false,
        );
        for _ in 0..MAX_REQUESTS {
            let id = client.invoke("adapter.state", json!({})).unwrap();
            assert!(matches!(receiver.try_recv(), Ok(Command::Invoke { .. })));
            deliver(&client.shared, id, json!({"ok":true}), false);
        }
        let messages = client.poll(MAX_REQUESTS);
        assert!(
            matches!(messages.first(), Some(Message::Event(Event { record_type, .. })) if record_type == "stream-end")
        );
        assert_eq!(client.poll(MAX_REQUESTS).len(), 1);
    }

    #[test]
    fn close_starts_with_unsettled_operations_and_reports_after_them() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        let id = client
            .invoke_cancellable(
                "connection.connect",
                json!({"intent":"when-available"}),
                None,
            )
            .unwrap();
        assert!(matches!(receiver.try_recv(), Ok(Command::Invoke { .. })));
        client.shared.wake();
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
        assert_eq!(client.close(), Ok(()));
        assert!(matches!(receiver.try_recv(), Ok(Command::Close)));
        deliver(&client.shared, CLOSE, json!({"state":"released"}), false);
        assert!(client.poll(1).is_empty());
        deliver(
            &client.shared,
            DRAIN,
            json!({"more":true,"records":[{"t":"stream-end"}]}),
            false,
        );
        deliver(
            &client.shared,
            id,
            json!({"ok":false,"error":{"code":"lifecycle.destroyed"}}),
            false,
        );
        assert!(matches!(
            client.poll(3).as_slice(),
            [Message::Event(_), Message::Reply { .. }, Message::Closed]
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn close_refusal_preserves_the_platform_error_and_allows_retry() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        assert_eq!(client.close(), Ok(()));
        assert!(matches!(receiver.try_recv(), Ok(Command::Close)));
        let refusal =
            json!({"ok":false,"error":{"code":"platform.failure","platform":{"code":"busy"}}});
        deliver(&client.shared, CLOSE, refusal.clone(), true);
        assert_eq!(
            client.poll(1),
            [Message::Error(Metadata::Structured(refusal))]
        );
        assert_eq!(client.close(), Ok(()));
        assert!(matches!(receiver.try_recv(), Ok(Command::Close)));
    }

    #[test]
    fn cancellation_uses_reserved_capacity_and_rejects_a_previous_client() {
        let (previous, _previous_receiver) = client(1, MetadataFormat::Structured);
        let previous_id = previous
            .invoke_cancellable("connection.connect", json!({}), None)
            .unwrap();
        let (client, receiver) = client(2, MetadataFormat::Structured);
        for _ in 0..MAX_REQUESTS - 1 {
            client.invoke("adapter.state", json!({})).unwrap();
        }
        let id = client
            .invoke_cancellable(
                "gatt.write",
                json!({"peerId":"fixture"}),
                Some(vec![0, 128, 255]),
            )
            .unwrap();
        assert_eq!(
            client.invoke("adapter.state", json!({})),
            Err(AdmissionError::Busy)
        );
        assert_eq!(
            client.cancel(previous_id),
            Err(AdmissionError::InvalidArguments)
        );
        client.cancel(id).unwrap();
        for _ in 0..MAX_REQUESTS - 1 {
            receiver.try_recv().unwrap();
        }
        let decode = |command: Command| -> Value {
            serde_json::from_str(&command.prepare().unwrap().unwrap()).unwrap()
        };
        let write = decode(receiver.try_recv().unwrap());
        let cancel = decode(receiver.try_recv().unwrap());
        assert_eq!(write["valueB64"], "AID/");
        assert_eq!(cancel["operationId"], write["operationId"]);
        assert_eq!(cancel["admission"], MAX_REQUESTS);
    }

    #[test]
    fn raw_companion_requests_get_a_teardown_ticket_and_reject_forged_identity() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        let id = client
            .invoke_json("companion.associate", "{}".into(), false, None)
            .unwrap();
        let arguments = receiver.try_recv().unwrap().prepare().unwrap().unwrap();
        let wire: Value = serde_json::from_str(&arguments).unwrap();
        assert_eq!(wire["operationId"], operation_id(id));
        assert_eq!(wire["admission"], 1);
        client
            .invoke_json(
                "connection.connect",
                r#"{"operationId":"outside","admission":9000}"#.into(),
                false,
                None,
            )
            .unwrap();
        assert_eq!(
            receiver.try_recv().unwrap().prepare(),
            Err("The session supplies operation identity")
        );
    }

    #[test]
    fn gatt_write_requires_binary_input() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        client
            .invoke_json("gatt.write", r#"{"valueB64":"AA=="}"#.into(), true, None)
            .unwrap();
        assert_eq!(
            receiver.try_recv().unwrap().prepare(),
            Err("Pass the write payload as bytes")
        );
    }

    #[test]
    fn duplicate_replies_cannot_consume_capacity_or_repeat_delivery() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        let id = client.invoke("adapter.state", json!({})).unwrap();
        receiver.try_recv().unwrap();
        for _ in 0..2 {
            deliver(&client.shared, id, json!({"ok":true}), false);
        }
        assert!(matches!(
            client.poll(2).as_slice(),
            [Message::Reply { id: reply, .. }] if *reply == id
        ));
        assert_eq!(lock(&client.shared.state).outstanding, 0);
    }

    #[test]
    fn oversized_ready_items_get_a_frame_to_themselves() {
        let (client, receiver) = client(1, MetadataFormat::Json);
        for _ in 0..3 {
            let id = client.invoke("adapter.state", json!({})).unwrap();
            receiver.try_recv().unwrap();
            deliver(
                &client.shared,
                id,
                json!({"ok":true,"value":"x".repeat(70_000)}),
                false,
            );
        }
        for _ in 0..3 {
            assert_eq!(client.poll_with_budget(16, 64 * 1024).len(), 1);
        }
        assert!(client.poll_with_budget(16, 64 * 1024).is_empty());
    }

    #[test]
    fn failure_in_one_record_preserves_its_neighbors_and_a_failed_drain_closes() {
        let (client, receiver) = client(1, MetadataFormat::Structured);
        client.shared.wake();
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
        deliver(
            &client.shared,
            DRAIN,
            json!({"more":true,"records":[
                {"t":"value","valueB64":"AA=="},
                {"t":"value","valueB64":"!"},
                {"t":"stream-end"}
            ]}),
            false,
        );
        assert!(matches!(
            client.poll(10).as_slice(),
            [Message::Event(_), Message::Error(_), Message::Event(_)]
        ));
        assert!(matches!(receiver.try_recv(), Ok(Command::Drain)));
        deliver(
            &client.shared,
            DRAIN,
            json!({"error":"retained-scan-failure"}),
            false,
        );
        assert!(matches!(receiver.try_recv(), Ok(Command::Close)));
        assert!(matches!(client.poll(10).as_slice(), [Message::Error(_)]));
    }

    #[test]
    fn advertisement_bytes_are_binary_and_keep_company_and_service_identity() {
        let Message::Event(event) = event(
            json!({
                "t":"adv","rssi":null,"rawRecordB64":"AID/",
                "manufacturerData":[{"companyId":107,"payloadB64":"AA=="}],
                "serviceData":[{"uuid":"fixture","payloadB64":"gA=="}]
            }),
            MetadataFormat::Json,
        ) else {
            panic!("expected advertisement")
        };
        assert_eq!(
            event.advertisement,
            Some(AdvertisementBytes {
                raw_record: Some(vec![0, 128, 255]),
                manufacturer_data: vec![(107, vec![0])],
                service_data: vec![("fixture".into(), vec![128])],
            })
        );
        assert_eq!(
            event.fields,
            Metadata::Json(r#"{"rssi":null,"t":"adv"}"#.into())
        );
    }
}
