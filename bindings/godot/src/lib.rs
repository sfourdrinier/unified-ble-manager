use godot::prelude::*;
use std::sync::Mutex;
use ubm_android::{
    AndroidHost, Client, MAX_GATT_VALUE_BYTES, MAX_INPUT_BYTES, Message, Metadata, MetadataFormat,
};

struct UbmExtension;

#[gdextension]
unsafe impl ExtensionLibrary for UbmExtension {}

static ANDROID_HOST: Mutex<Option<AndroidHost>> = Mutex::new(None);

#[derive(GodotClass)]
#[class(base=Node, init)]
struct UbmBle {
    base: Base<Node>,
    client: Option<Client>,
}

#[godot_api]
impl UbmBle {
    /// Begin opening a session. Poll for the admission record.
    #[func]
    fn open(&mut self) -> bool {
        if self.client.is_some() {
            return false;
        }
        let host = ANDROID_HOST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(host) = host else {
            godot_error!(
                "UBM Android BLE host is unavailable. Enable the Android plugin in the export."
            );
            return false;
        };
        match host.open_with_metadata(MetadataFormat::Json) {
            Ok(client) => {
                self.client = Some(client);
                true
            }
            Err(error) => {
                godot_error!("UBM Android BLE session worker: {error}");
                false
            }
        }
    }

    /// Queue an operation through the UBM session. Zero means local refusal.
    #[func]
    fn request(&self, operation: GString, args_json: GString) -> i64 {
        self.submit(operation, args_json, None, false)
    }

    #[func]
    fn request_cancellable(&self, operation: GString, args_json: GString) -> i64 {
        self.submit(operation, args_json, None, true)
    }

    #[func]
    fn request_bytes(&self, operation: GString, args_json: GString, value: PackedByteArray) -> i64 {
        self.submit(operation, args_json, Some(value), true)
    }

    #[func]
    fn cancel(&self, request: i64) -> i64 {
        self.client
            .as_ref()
            .and_then(|client| client.cancel(request).ok())
            .unwrap_or(0)
    }

    /// Decode the standard Heart Rate Measurement using UBM's shared codec.
    #[func]
    fn decode_heart_rate(&self, value: PackedByteArray) -> VarDictionary {
        use ubm_core::profiles::{HeartRateContact, parse_heart_rate_measurement};

        let mut row = VarDictionary::new();
        match parse_heart_rate_measurement(value.as_slice()) {
            Ok(measurement) => {
                row.set("bpm", i64::from(measurement.beats_per_minute()));
                let contact = match measurement.contact() {
                    HeartRateContact::Unsupported => "unavailable",
                    HeartRateContact::NotDetected => "not-detected",
                    HeartRateContact::Detected => "detected",
                };
                row.set("contact", contact);
                row.set(
                    "rr_ms",
                    &PackedFloat64Array::from(
                        measurement
                            .rr_intervals_seconds()
                            .iter()
                            .map(|seconds| seconds * 1_000.0)
                            .collect::<Vec<_>>(),
                    ),
                );
            }
            Err(error) => row.set("error", error.code().as_str()),
        }
        row
    }

    fn submit(
        &self,
        operation: GString,
        args_json: GString,
        value: Option<PackedByteArray>,
        cancellable: bool,
    ) -> i64 {
        let Some(client) = &self.client else {
            return 0;
        };
        if args_json.len() > MAX_INPUT_BYTES
            || value
                .as_ref()
                .is_some_and(|value| value.len() > MAX_GATT_VALUE_BYTES)
        {
            godot_warn!("UBM BLE operation {operation} exceeds the request size limit");
            return 0;
        }
        let result = client.invoke_json(
            &operation.to_string(),
            args_json.to_string(),
            cancellable,
            value.as_ref().map(|bytes| bytes.as_slice().to_vec()),
        );
        match result {
            Ok(id) => id,
            Err(error) => {
                godot_warn!("UBM BLE operation {operation} refused locally: {error:?}");
                0
            }
        }
    }

    /// Read ready notifications and operation results without calling JNI.
    #[func]
    fn poll(&mut self) -> Array<VarDictionary> {
        let mut result = Array::new();
        let Some(client) = &self.client else {
            return result;
        };
        for message in client.poll_with_budget(16, 64 * 1024) {
            let mut row = VarDictionary::new();
            match message {
                Message::Opened(data) => {
                    row.set("kind", "opened");
                    set_metadata(&mut row, data);
                }
                Message::Reply {
                    id,
                    envelope,
                    value,
                } => {
                    row.set("kind", "reply");
                    row.set("id", id);
                    set_metadata(&mut row, envelope);
                    if let Some(value) = value {
                        row.set("value", &PackedByteArray::from(value));
                    }
                }
                Message::Event(event) => {
                    row.set("kind", "event");
                    row.set("record_type", &GString::from(&event.record_type));
                    set_metadata(&mut row, event.fields);
                    if let Some(value) = event.value {
                        row.set("value", &PackedByteArray::from(value));
                    }
                    if let Some(advertisement) = event.advertisement {
                        let mut bytes = VarDictionary::new();
                        if let Some(raw) = advertisement.raw_record {
                            bytes.set("raw_record", &PackedByteArray::from(raw));
                        }
                        let mut manufacturers = Array::<VarDictionary>::new();
                        for (id, payload) in advertisement.manufacturer_data {
                            let mut entry = VarDictionary::new();
                            entry.set("company_id", i64::from(id));
                            entry.set("payload", &PackedByteArray::from(payload));
                            manufacturers.push(&entry);
                        }
                        let mut services = Array::<VarDictionary>::new();
                        for (uuid, payload) in advertisement.service_data {
                            let mut entry = VarDictionary::new();
                            entry.set("uuid", &GString::from(&uuid));
                            entry.set("payload", &PackedByteArray::from(payload));
                            services.push(&entry);
                        }
                        bytes.set("manufacturer_data", &manufacturers);
                        bytes.set("service_data", &services);
                        row.set("advertisement", &bytes);
                    }
                }
                Message::OpenFailed(error) => {
                    row.set("kind", "error");
                    set_metadata(&mut row, error);
                    self.client = None;
                }
                Message::Error(error) => {
                    row.set("kind", "error");
                    set_metadata(&mut row, error);
                }
                Message::Closed => {
                    row.set("kind", "closed");
                    row.set("json", "{}");
                    self.client = None;
                }
            }
            result.push(&row);
        }
        result
    }

    /// Begin closing. Poll for actual release or a retryable refusal.
    #[func]
    fn close(&self) -> bool {
        self.client
            .as_ref()
            .is_none_or(|client| client.close().is_ok())
    }
}

fn set_metadata(row: &mut VarDictionary, metadata: Metadata) {
    if let Metadata::Json(text) = metadata {
        row.set("json", &GString::from(&text));
    } else {
        godot_error!("UBM BLE host did not project metadata for Godot");
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use jni::EnvUnowned;
    use jni::errors::{LogErrorAndDefault, Result};
    use jni::objects::{Global, JObject};

    static ATTACHMENT: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

    #[unsafe(no_mangle)]
    extern "system" fn Java_com_ubm_godot_UbmAndroidHost_nativeAttach<'local>(
        mut unowned: EnvUnowned<'local>,
        owner: JObject<'local>,
        application: JObject<'local>,
    ) -> bool {
        unowned
            .with_env(|env| -> Result<bool> {
                let host = AndroidHost::new(env, &application)?;
                let owner = env.new_global_ref(&owner)?;
                let mut attachment = ATTACHMENT
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut current = ANDROID_HOST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *attachment = Some(owner);
                *current = Some(host);
                Ok(true)
            })
            .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_com_ubm_godot_UbmAndroidHost_nativeDetach<'local>(
        mut unowned: EnvUnowned<'local>,
        owner: JObject<'local>,
    ) {
        unowned
            .with_env(|env| -> Result<()> {
                let mut attachment = ATTACHMENT
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(attached) = attachment.as_ref() {
                    if env.is_same_object(&owner, attached.as_obj())? {
                        let mut current = ANDROID_HOST
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *attachment = None;
                        *current = None;
                    }
                }
                Ok(())
            })
            .resolve::<LogErrorAndDefault>();
    }
}
