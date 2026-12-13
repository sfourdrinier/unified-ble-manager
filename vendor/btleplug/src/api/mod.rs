// btleplug Source Code File
//
// Copyright 2020 Nonpolynomial Labs LLC. All rights reserved.
//
// Licensed under the BSD 3-Clause license. See LICENSE file in the project root
// for full license information.
//
// Some portions of this file are taken and/or modified from Rumble
// (https://github.com/mwylde/rumble), using a dual MIT/Apache License under the
// following copyright:
//
// Copyright (c) 2014 The Rust Project Developers

//! The `api` module contains the traits and types which make up btleplug's API. These traits have a
//! different implementation for each supported platform, but only one implementation can be found
//! on any given platform. These implementations are in the [`platform`](crate::platform) module.
//!
//! You will may want to import both the traits and their implementations, like:
//! ```
//! use btleplug::api::{Central, Manager as _, Peripheral as _};
//! use btleplug::platform::{Adapter, Manager, Peripheral};
//! ```

pub(crate) mod bdaddr;
pub mod bleuuid;

use crate::Result;
use async_trait::async_trait;
use bitflags::bitflags;
use futures::stream::{Stream, StreamExt};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "serde")]
use serde_cr as serde;
use std::{
    collections::{BTreeSet, HashMap},
    fmt::{self, Debug, Display, Formatter},
    pin::Pin,
    time::Duration,
};
use uuid::Uuid;

pub use self::bdaddr::{BDAddr, ParseBDAddrError};

use crate::platform::PeripheralId;

/// The default MTU size for a peripheral.
pub const DEFAULT_MTU_SIZE: u16 = 23;

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum AddressType {
    Random,
    #[default]
    Public,
}

impl AddressType {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(v: &str) -> Option<AddressType> {
        match v {
            "public" => Some(AddressType::Public),
            "random" => Some(AddressType::Random),
            _ => None,
        }
    }

    pub fn from_u8(v: u8) -> Option<AddressType> {
        match v {
            1 => Some(AddressType::Public),
            2 => Some(AddressType::Random),
            _ => None,
        }
    }

    pub fn num(&self) -> u8 {
        match *self {
            AddressType::Public => 1,
            AddressType::Random => 2,
        }
    }
}

/// One desktop callback observation, before native queues and fanout. All
/// samples share the same monotonic origin for the life of this linked radio.
/// Keep integer-backed clocks until the host converts them to milliseconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotificationReceipt {
    pub utc: std::time::SystemTime,
    pub monotonic: Duration,
}

impl NotificationReceipt {
    pub(crate) fn origin() -> std::time::Instant {
        use std::{sync::LazyLock, time::Instant};
        static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
        *ORIGIN
    }

    pub fn capture() -> Self {
        let monotonic = Self::origin().elapsed();
        Self {
            utc: std::time::SystemTime::now(),
            monotonic,
        }
    }
}

/// A notification sent from a peripheral due to a change in a value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValueNotification {
    /// UUID of the characteristic that fired the notification.
    pub uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): [`Characteristic::instance`] of the
    /// characteristic that fired.
    pub instance: u64,
    /// UUID of the service that contains the characteristic.
    pub service_uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): [`Service::instance`] of the service
    /// that contains the characteristic.
    pub service_instance: u64,
    /// The new value of the characteristic.
    pub value: Vec<u8>,
    /// A native value callback failed. The bytes are not a successful empty
    /// notification; the exact attribute owner must terminalize its source.
    /// `ubm-native` errors `notification-fault-quota`,
    /// `notification-broadcast-overflow`, and
    /// `notification-overflow-evidence-omitted` are peer-wide rather than
    /// specific to the route carried by this record. The last code reports
    /// bounded receiver evidence saturation: `omittedCount` is a saturating
    /// count of omitted overflow diagnostics and `tailUncertain` is `true`.
    /// It does not preserve their individual routes or error details.
    /// Individually retained overflow errors carry the original error's
    /// domain, code and message in `originalDomain`, `originalCode` and
    /// `originalMessage`; `originalMetadataStart` and `originalMetadataCount`
    /// delimit its ordered metadata entries within this error's metadata,
    /// including duplicate keys and keys also used by the wrapper.
    /// A `notification-fault-quota` with `sequenceExhausted=true` is a
    /// permanent legacy broadcast terminal, retained across graph clears.
    pub source_failure: Option<crate::PlatformError>,
    /// Absent when no source clock was observed. Never stamp on queue drain.
    pub receipt: Option<NotificationReceipt>,
    /// UBM patch (UBM_PATCHES.md #10): notifications of this peripheral
    /// that this stream's receiver missed immediately before this one,
    /// because it fell behind the platform's bounded notification broadcast
    /// (tokio `RecvError::Lagged`). Their characteristics are unknown.
    /// Upstream dropped the lag silently.
    pub lost_before: u64,
}

/// A peer-wide notification stream record. Lag refers to overwritten broadcast
/// records, whose characteristics and individual ordering are unknown. Retained
/// terminal records may subsequently be replayed even if included in the count.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationEvent {
    Value(ValueNotification),
    Lagged { skipped_records: u64 },
}

bitflags! {
    /// A set of properties that indicate what operations are supported by a Characteristic.
    #[derive(Default, Debug, PartialEq, Eq, Ord, PartialOrd, Clone, Copy)]
    pub struct CharPropFlags: u8 {
        const BROADCAST = 0x01;
        const READ = 0x02;
        const WRITE_WITHOUT_RESPONSE = 0x04;
        const WRITE = 0x08;
        const NOTIFY = 0x10;
        const INDICATE = 0x20;
        const AUTHENTICATED_SIGNED_WRITES = 0x40;
        const EXTENDED_PROPERTIES = 0x80;
    }
}

/// An inclusion edge to a service instance in the same discovered graph.
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, Clone)]
pub struct IncludedService {
    pub uuid: Uuid,
    pub instance: u64,
}

/// A GATT service. Services are groups of characteristics, which may be standard or
/// device-specific.
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, Clone)]
pub struct Service {
    /// The UUID for this service.
    pub uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): this attribute's instance among
    /// attributes that share its UUID under the same parent. It is the ATT
    /// handle where the OS reports one (BlueZ object path, WinRT
    /// `AttributeHandle`) and the discovery position otherwise
    /// (CoreBluetooth). Two same-UUID siblings always differ here, so the
    /// sets below keep both, and ordering by (UUID, instance) is handle or
    /// discovery order.
    pub instance: u64,
    /// Whether this is a primary service.
    pub primary: Option<bool>,
    /// `None` is unobserved; `Some([])` is an observed empty inclusion list.
    pub included_services: Option<Vec<IncludedService>>,
    /// The characteristics of this service.
    pub characteristics: BTreeSet<Characteristic>,
}

/// A Bluetooth characteristic. Characteristics are the main way you will interact with other
/// bluetooth devices. Characteristics are identified by a UUID which may be standardized
/// (like 0x2803, which identifies a characteristic for reading heart rate measurements) but more
/// often are specific to a particular device. The standard set of characteristics can be found
/// [here](https://www.bluetooth.com/specifications/gatt/characteristics).
///
/// A characteristic may be interacted with in various ways depending on its properties. You may be
/// able to write to it, read from it, set its notify or indicate status, or send a command to it.
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, Clone)]
pub struct Characteristic {
    /// The UUID for this characteristic. This uniquely identifies its behavior.
    pub uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): this attribute's instance among
    /// attributes that share its UUID under the same parent. It is the ATT
    /// handle where the OS reports one (BlueZ object path, WinRT
    /// `AttributeHandle`) and the discovery position otherwise
    /// (CoreBluetooth). Two same-UUID siblings always differ here, so the
    /// sets below keep both, and ordering by (UUID, instance) is handle or
    /// discovery order.
    pub instance: u64,
    /// The UUID of the service this characteristic belongs to.
    pub service_uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): [`Service::instance`] of the owning
    /// service.
    pub service_instance: u64,
    /// The set of properties for this characteristic, which indicate what functionality it
    /// supports. If you attempt an operation that is not supported by the characteristics (for
    /// example setting notify on one without the NOTIFY flag), that operation will fail.
    pub properties: CharPropFlags,
    /// The descriptors of this characteristic.
    pub descriptors: BTreeSet<Descriptor>,
}

impl Display for Characteristic {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(
            f,
            "uuid: {:?}, char properties: {:?}",
            self.uuid, self.properties
        )
    }
}

/// Add doc
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, Clone)]
pub struct Descriptor {
    /// The UUID for this descriptor. This uniquely identifies its behavior.
    pub uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): this attribute's instance among
    /// attributes that share its UUID under the same parent. It is the ATT
    /// handle where the OS reports one (BlueZ object path, WinRT
    /// `AttributeHandle`) and the discovery position otherwise
    /// (CoreBluetooth). Two same-UUID siblings always differ here, so the
    /// sets below keep both, and ordering by (UUID, instance) is handle or
    /// discovery order.
    pub instance: u64,
    /// The UUID of the service this descriptor belongs to.
    pub service_uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): [`Service::instance`] of the owning
    /// service.
    pub service_instance: u64,
    /// The UUID of the characteristic this descriptor belongs to.
    pub characteristic_uuid: Uuid,
    /// UBM patch (UBM_PATCHES.md #6): [`Characteristic::instance`] of the
    /// owning characteristic.
    pub characteristic_instance: u64,
}

impl Display for Descriptor {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "uuid: {:?}", self.uuid)
    }
}

/// The properties of this peripheral, as determined by the advertising reports we've received for
/// it.
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Debug, Default, Clone)]
pub struct PeripheralProperties {
    /// The address of this peripheral
    pub address: BDAddr,
    /// The type of address (either random or public)
    pub address_type: Option<AddressType>,
    /// The GAP local name. This is generally a human-readable string that identifies the type of device.
    pub local_name: Option<String>,
    /// The advertisement name. May be different than local_name.
    pub advertisement_name: Option<String>,
    /// The transmission power level for the device
    pub tx_power_level: Option<i16>,
    /// The most recent Received Signal Strength Indicator for the device
    pub rssi: Option<i16>,
    /// Advertisement data specific to the device manufacturer. The keys of this map are
    /// 'manufacturer IDs', while the values are arbitrary data.
    pub manufacturer_data: HashMap<u16, Vec<u8>>,
    /// Advertisement data specific to a service. The keys of this map are
    /// 'Service UUIDs', while the values are arbitrary data.
    pub service_data: HashMap<Uuid, Vec<u8>>,
    /// Advertised services for this device
    pub services: Vec<Uuid>,
    pub class: Option<u32>,
}

/// Windows-native scan request; no Android scan controls are implied.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
pub enum WindowsScanningMode {
    Passive,
    #[default]
    Active,
    None,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
pub struct WindowsScanOptions {
    pub mode: WindowsScanningMode,
    pub allow_extended_advertisements: bool,
}

impl WindowsScanOptions {
    pub fn validate_runtime(
        self,
        none_present: bool,
        extended_present: bool,
        adapter_extended: bool,
    ) -> crate::Result<()> {
        if self.mode == WindowsScanningMode::None && !none_present {
            return Err(crate::Error::NotSupported(
                "WinRT None reception is absent on this runtime".to_owned(),
            ));
        }
        if self.allow_extended_advertisements && (!extended_present || !adapter_extended) {
            return Err(crate::Error::NotSupported(
                "WinRT extended reception requires the runtime API and default-adapter support"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod windows_scan_tests {
    use super::{WindowsScanOptions, WindowsScanningMode};
    #[test]
    fn versioned_controls_refuse_missing_runtime_or_adapter_support_without_substitution() {
        for mode in [WindowsScanningMode::Active, WindowsScanningMode::Passive] {
            assert!(
                WindowsScanOptions {
                    mode,
                    allow_extended_advertisements: false
                }
                .validate_runtime(false, false, false)
                .is_ok()
            );
        }
        let none = WindowsScanOptions {
            mode: WindowsScanningMode::None,
            allow_extended_advertisements: false,
        };
        assert!(matches!(
            none.validate_runtime(false, true, true),
            Err(crate::Error::NotSupported(_))
        ));
        assert!(none.validate_runtime(true, false, false).is_ok());
        for (api, adapter) in [(false, false), (false, true), (true, false)] {
            let extended = WindowsScanOptions {
                mode: WindowsScanningMode::Active,
                allow_extended_advertisements: true,
            };
            assert!(matches!(
                extended.validate_runtime(true, api, adapter),
                Err(crate::Error::NotSupported(_))
            ));
        }
        assert!(
            WindowsScanOptions {
                mode: WindowsScanningMode::None,
                allow_extended_advertisements: true
            }
            .validate_runtime(true, true, true)
            .is_ok()
        );
        assert_eq!(
            WindowsScanOptions::default(),
            WindowsScanOptions {
                mode: WindowsScanningMode::Active,
                allow_extended_advertisements: false
            }
        );
    }
}

/// The filter used when scanning for BLE devices.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
pub struct ScanFilter {
    /// If the filter contains at least one service UUID, only devices supporting at least one of
    /// the given services will be available.
    pub services: Vec<Uuid>,
    /// UBM patch (UBM_PATCHES.md #8): whether the OS reports every
    /// advertisement of a peer (`Some(true)`) or filters repeats
    /// (`Some(false)`: CoreBluetooth `AllowDuplicatesKey: NO`, BlueZ
    /// `DuplicateData: false`). `None` keeps upstream's default (report
    /// every advertisement). WinRT has no duplicate filter and reports every
    /// advertisement either way.
    #[cfg_attr(feature = "serde", serde(default))]
    pub allow_duplicates: Option<bool>,
    /// UBM patch (UBM_PATCHES.md #12): a local-name prefix the OS may use to
    /// narrow discovery. BlueZ receives it as the `SetDiscoveryFilter`
    /// `Pattern` (which also matches an address prefix, so it only narrows:
    /// the caller still filters by name). CoreBluetooth and WinRT have no
    /// name filter and ignore it. `None` sets no pattern.
    #[cfg_attr(feature = "serde", serde(default))]
    pub name_prefix: Option<String>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub windows: Option<WindowsScanOptions>,
}

/// Current BLE connection parameters as reported by the OS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectionParameters {
    /// Connection interval in microseconds (typically 7_500..4_000_000).
    pub interval_us: u32,
    /// Slave latency in number of connection events (0..499).
    pub latency: u16,
    /// Supervision timeout in microseconds (100_000..32_000_000).
    pub supervision_timeout_us: u32,
}

/// One native getter outcome; failures belong to the observation source.
pub type ConnectionParametersReport =
    std::result::Result<ConnectionParameters, crate::PlatformError>;

/// Preferred connection parameter presets for requesting updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionParameterPreset {
    /// Balanced between throughput and power (default).
    Balanced,
    /// Low latency, high throughput. Use temporarily for bulk transfers.
    ThroughputOptimized,
    /// Reduced power consumption, higher latency.
    PowerOptimized,
}

/// The type of write operation to use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteType {
    /// A write operation where the device is expected to respond with a confirmation or error. Also
    /// known as a request.
    WithResponse,
    /// A write-without-response, also known as a command.
    WithoutResponse,
}

/// UBM patch (UBM_PATCHES.md #14): what the platform says a characteristic
/// read value is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadProvenance {
    /// The platform attributed the value to the ATT read response.
    ReadResponse,
    /// The platform reports read responses and notifications through one
    /// callback, and the characteristic could notify when the value arrived:
    /// the value is the read response or a notification/indication.
    ReadOrNotification,
}

/// Peripheral is the device that you would like to communicate with (the "server" of BLE). This
/// struct contains both the current state of the device (its properties, characteristics, etc.)
/// as well as functions for communication.
#[async_trait]
pub trait Peripheral: Send + Sync + Clone + Debug {
    /// Returns the unique identifier of the peripheral.
    fn id(&self) -> PeripheralId;

    /// Returns the MAC address of the peripheral.
    fn address(&self) -> BDAddr;

    /// Returns the currently negotiated mtu size
    fn mtu(&self) -> u16;

    /// Returns the set of properties associated with the peripheral. These may be updated over time
    /// as additional advertising reports are received.
    async fn properties(&self) -> Result<Option<PeripheralProperties>>;

    /// The set of services we've discovered for this device. This will be empty until
    /// `discover_services` is called.
    fn services(&self) -> BTreeSet<Service>;

    /// Services present without characteristics. Each entry is
    /// `(uuid, instance, "os-reserved" | "access-denied")`. Open services
    /// are omitted. The default is no restrictions.
    fn service_restrictions(&self) -> Vec<(Uuid, u64, &'static str)> {
        Vec::new()
    }

    /// The set of characteristics we've discovered for this device. This will be empty until
    /// `discover_services` is called.
    fn characteristics(&self) -> BTreeSet<Characteristic> {
        self.services()
            .iter()
            .flat_map(|service| service.characteristics.clone().into_iter())
            .collect()
    }

    /// Returns true iff we are currently connected to the device.
    async fn is_connected(&self) -> Result<bool>;

    /// Creates a connection to the device. If this method returns Ok there has been successful
    /// connection. Note that peripherals allow only one connection at a time. Operations that
    /// attempt to communicate with a device will fail until it is connected.
    async fn connect(&self) -> Result<()>;

    /// Like [`connect`](Peripheral::connect), but returns [`Error::TimedOut`](crate::Error::TimedOut)
    /// if the connection is not established within the given duration.
    async fn connect_with_timeout(&self, timeout: Duration) -> Result<()> {
        tokio::time::timeout(timeout, self.connect())
            .await
            .map_err(|_| crate::Error::TimedOut(timeout))?
    }

    /// Terminates a connection to the device.
    async fn disconnect(&self) -> Result<()>;

    /// Discovers all services for the device, including their characteristics.
    async fn discover_services(&self) -> Result<()>;

    /// Like [`discover_services`](Peripheral::discover_services), but returns
    /// [`Error::TimedOut`](crate::Error::TimedOut) if discovery does not complete within the
    /// given duration.
    async fn discover_services_with_timeout(&self, timeout: Duration) -> Result<()> {
        tokio::time::timeout(timeout, self.discover_services())
            .await
            .map_err(|_| crate::Error::TimedOut(timeout))?
    }

    /// Write some data to the characteristic. Returns an error if the write couldn't be sent or (in
    /// the case of a write-with-response) if the device returns an error.
    async fn write(
        &self,
        characteristic: &Characteristic,
        data: &[u8],
        write_type: WriteType,
    ) -> Result<()>;

    /// Sends a read request to the device. Returns either an error if the request was not accepted
    /// or the response from the device.
    async fn read(&self, characteristic: &Characteristic) -> Result<Vec<u8>>;

    /// Enables either notify or indicate (depending on support) for the specified characteristic.
    async fn subscribe(&self, characteristic: &Characteristic) -> Result<()>;

    /// First CCCD write. `Some(true)` is notification, `Some(false)` is
    /// indication, and `None` is [`subscribe`](Self::subscribe). Platforms
    /// that cannot choose a mode keep [`subscribe`].
    async fn subscribe_selecting(
        &self,
        characteristic: &Characteristic,
        notify: Option<bool>,
    ) -> Result<()> {
        let _ = notify;
        self.subscribe(characteristic).await
    }

    /// Disables either notify or indicate (depending on support) for the specified characteristic.
    async fn unsubscribe(&self, characteristic: &Characteristic) -> Result<()>;

    /// Returns a stream of notifications for characteristic value updates. The stream will receive
    /// a notification when a value notification or indication is received from the device.
    /// The stream will remain valid across connections and can be queried before any connection
    /// is made.
    async fn notifications(&self) -> Result<Pin<Box<dyn Stream<Item = ValueNotification> + Send>>>;

    /// Returns peer-wide ordered notifications and any observed broadcast gaps.
    /// Platforms without a broadcast lag signal yield only value events.
    async fn notification_events(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = NotificationEvent> + Send>>> {
        Ok(Box::pin(
            self.notifications().await?.map(NotificationEvent::Value),
        ))
    }

    /// Write some data to the descriptor. Returns an error if the write couldn't be sent or (in
    /// the case of a write-with-response) if the device returns an error.
    async fn write_descriptor(&self, descriptor: &Descriptor, data: &[u8]) -> Result<()>;

    /// Sends a read descriptor request to the device. Returns either an error if the request
    /// was not accepted or the response from the device.
    async fn read_descriptor(&self, descriptor: &Descriptor) -> Result<Vec<u8>>;

    /// Returns current connection parameters, if available on this platform.
    /// Returns `Ok(None)` if the platform doesn't support reading parameters.
    /// Returns `Err` if not connected.
    async fn connection_parameters(&self) -> Result<Option<ConnectionParameters>> {
        Err(crate::Error::NotSupported(
            "connection_parameters".to_string(),
        ))
    }

    /// Request a connection parameter update using a preset.
    /// This is a request — the remote device may accept or reject.
    /// Returns `Err(NotSupported)` on platforms that don't support this.
    async fn request_connection_parameters(
        &self,
        _preset: ConnectionParameterPreset,
    ) -> Result<()> {
        Err(crate::Error::NotSupported(
            "request_connection_parameters".to_string(),
        ))
    }

    /// Read the current RSSI (signal strength) for this peripheral, in dBm.
    ///
    /// Behavior varies by platform:
    /// - **macOS/iOS/Android**: Actively reads RSSI from the connected device.
    /// - **Linux**: Returns the latest RSSI from BlueZ device properties.
    /// - **Windows**: Returns the most recent RSSI from advertisements
    ///   (requires scanning to be active for fresh values).
    ///
    /// Returns `Err(NotConnected)` if not connected (except Windows, which may
    /// return a cached scan value).
    async fn read_rssi(&self) -> Result<i16> {
        Err(crate::Error::NotSupported("read_rssi".to_string()))
    }
}

/// UBM patch (UBM_PATCHES.md #17): where an [`AdvertisementReport`]'s data
/// comes from.
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ReportSource {
    /// The data of this one advertisement (CoreBluetooth
    /// `didDiscoverPeripheral:advertisementData:RSSI:`, a WinRT
    /// `BluetoothLEAdvertisementReceivedEventArgs`).
    #[default]
    Advertisement,
    /// The OS's current state for the device, merged across advertisements
    /// (BlueZ `Device1` properties): the OS reports no single advertisement.
    DeviceState,
}

/// UBM patch (UBM_PATCHES.md #17): one sighting of a device, as the OS
/// reported it. Upstream turned only some sightings into events and made
/// listeners read the peripheral's merged properties afterwards, so an
/// observation could miss the sighting entirely or carry another
/// advertisement's data.
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AdvertisementReport {
    /// Address identity captured with this sighting, never read later from
    /// a mutable merged peripheral cache.
    pub address_type: Option<AddressType>,
    pub source: ReportSource,
    pub local_name: Option<String>,
    pub rssi: Option<i16>,
    pub tx_power_level: Option<i16>,
    pub manufacturer_data: HashMap<u16, Vec<u8>>,
    pub service_data: HashMap<Uuid, Vec<u8>>,
    pub services: Vec<Uuid>,
    /// CoreBluetooth `CBAdvertisementDataSolicitedServiceUUIDsKey`.
    pub solicited_services: Option<Vec<Uuid>>,
    /// CoreBluetooth `CBAdvertisementDataOverflowServiceUUIDsKey`.
    pub overflow_services: Option<Vec<Uuid>>,
    /// CoreBluetooth `CBAdvertisementDataIsConnectable`.
    pub connectable: Option<bool>,
}

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
/// The state of the Central
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CentralState {
    Unknown = 0,
    PoweredOn = 1,
    PoweredOff = 2,
    /// UBM patch (UBM_PATCHES.md #7): the OS is resetting the adapter
    /// (CoreBluetooth `CBManagerStateResetting`).
    Resetting = 3,
    /// UBM patch (UBM_PATCHES.md #7): this host has no usable Bluetooth LE
    /// central (CoreBluetooth `CBManagerStateUnsupported`).
    Unsupported = 4,
    /// UBM patch (UBM_PATCHES.md #7): the OS refuses this process the
    /// adapter (CoreBluetooth `CBManagerStateUnauthorized`).
    Unauthorized = 5,
}

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceUncertaintyPlatform {
    /// Platform error domain, retained as an owned value so every host can
    /// surface the same portable event without borrowing a native error.
    pub domain: String,
    pub code: String,
    pub message: String,
    pub metadata: HashMap<String, String>,
}

impl From<crate::PlatformError> for SourceUncertaintyPlatform {
    fn from(error: crate::PlatformError) -> Self {
        Self {
            domain: error.domain.to_owned(),
            code: error.code,
            message: error.message,
            metadata: error
                .metadata
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        }
    }
}

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CentralEvent {
    DeviceDiscovered(PeripheralId),
    DeviceUpdated(PeripheralId),
    DeviceConnected(PeripheralId),
    DeviceDisconnected(PeripheralId),
    /// Only emitted on the corebluetooth subsystem
    DeviceServicesModified(PeripheralId),
    /// The native source cannot establish the current graph or callback tail.
    /// This does not assert a physical disconnect or a service-change event.
    DeviceSourceUncertain {
        id: PeripheralId,
        /// Exact accepted native graph before invalidation, when one existed.
        graph: Option<(String, u64, u64)>,
        /// The native callback's platform detail, when the platform supplied
        /// one. This is observation detail, never an attribution to a newer
        /// UUID-reused peer owner.
        platform: Option<SourceUncertaintyPlatform>,
    },
    /// A successful discovery replaced this exact previously accepted graph.
    DeviceGraphRetired {
        id: PeripheralId,
        graph: (String, u64, u64),
    },
    /// Emitted when a Manufacturer Data advertisement has been received from a device
    ManufacturerDataAdvertisement {
        id: PeripheralId,
        manufacturer_data: HashMap<u16, Vec<u8>>,
    },
    /// Emitted when a Service Data advertisement has been received from a device
    ServiceDataAdvertisement {
        id: PeripheralId,
        service_data: HashMap<Uuid, Vec<u8>>,
    },
    /// Emitted when the advertised services for a device has been updated
    ServicesAdvertisement {
        id: PeripheralId,
        services: Vec<Uuid>,
    },
    /// Emitted when an RSSI (signal strength) update is received for a device.
    /// This may come from advertisements during scanning, or from an active
    /// `read_rssi()` call on connected platforms.
    RssiUpdate {
        id: PeripheralId,
        rssi: i16,
    },
    StateUpdate(CentralState),
    /// UBM patch (UBM_PATCHES.md #10): this event stream's receiver fell
    /// behind the adapter's bounded event broadcast and `skipped` events
    /// were lost (tokio `RecvError::Lagged`). Upstream dropped the lag
    /// silently, so a lost connect, disconnect or state change went
    /// unnoticed.
    EventsLost {
        skipped: u64,
    },
    /// UBM patch (UBM_PATCHES.md #17): one sighting of a device, with its
    /// own data (see [`AdvertisementReport::source`]).
    Advertisement {
        id: PeripheralId,
        report: AdvertisementReport,
    },
    /// One advertisement captured under the owning callback-ingress epoch.
    /// Consumers must preserve this immutable stamp instead of associating it
    /// with a later scan at dequeue time. CoreBluetooth cannot assert an RF
    /// scan generation because its callbacks carry no scan identity.
    AdvertisementScoped {
        id: PeripheralId,
        report: AdvertisementReport,
        ingress_epoch: u64,
    },
    /// Ordered internal scan-ingress marker. The desktop bridge acknowledges
    /// it only after every earlier scoped advertisement has traversed its
    /// event-stream handoff.
    ScanIngressFence {
        ingress_epoch: u64,
        fence_id: u64,
    },
    /// UBM patch (UBM_PATCHES.md #17): a sighting whose data the OS could
    /// not be asked for (BlueZ `Device1` properties unreadable); reported
    /// instead of dropped.
    AdvertisementUnread {
        id: PeripheralId,
        detail: String,
    },
}

/// Central is the "client" of BLE. It's able to scan for and establish connections to peripherals.
/// A Central can be obtained from [`Manager::adapters()`].
#[async_trait]
pub trait Central: Send + Sync + Clone {
    type Peripheral: Peripheral;

    /// Retrieve a stream of `CentralEvent`s. This stream will receive notifications when events
    /// occur for this Central module. See [`CentralEvent`] for the full set of possible events.
    async fn events(&self) -> Result<Pin<Box<dyn Stream<Item = CentralEvent> + Send>>>;

    /// Starts a scan for BLE devices. This scan will generally continue until explicitly stopped,
    /// although this may depend on your Bluetooth adapter. Discovered devices will be announced
    /// to subscribers of `events` and will be available via `peripherals()`.
    /// The filter can be used to scan only for specific devices. While some implementations might
    /// ignore (parts of) the filter and make additional devices available, other implementations
    /// might require at least one filter for security reasons. Cross-platform code should provide
    /// a filter, but must be able to handle devices, which do not fit into the filter.
    async fn start_scan(&self, filter: ScanFilter) -> Result<()>;

    /// Stops scanning for BLE devices.
    async fn stop_scan(&self) -> Result<()>;

    /// Returns the list of [`Peripheral`]s that have been discovered so far. Note that this list
    /// may contain peripherals that are no longer available.
    async fn peripherals(&self) -> Result<Vec<Self::Peripheral>>;

    /// Returns a particular [`Peripheral`] by its address if it has been discovered.
    async fn peripheral(&self, id: &PeripheralId) -> Result<Self::Peripheral>;

    /// Add a [`Peripheral`] from a MAC address without a scan result. Not supported on all Bluetooth systems.
    async fn add_peripheral(&self, address: &PeripheralId) -> Result<Self::Peripheral>;

    /// Clears the list of [`Peripheral`]s that have been discovered so far. Connected peripherals
    /// should be disconnected before calling this method. On platforms that do not cache peripherals
    /// locally (e.g. BlueZ on Linux), this is a no-op.
    async fn clear_peripherals(&self) -> Result<()>;

    /// Get information about the Bluetooth adapter being used, such as the model or type.
    ///
    /// The details of this are platform-specific andyou should not attempt to parse it, but it may
    /// be useful for debug logs.
    async fn adapter_info(&self) -> Result<String>;

    /// Get information about the Bluetooth adapter state.
    async fn adapter_state(&self) -> Result<CentralState>;
}

/// The Manager is the entry point to the library, providing access to all the Bluetooth adapters on
/// the system. You can obtain an instance from [`platform::Manager::new()`](crate::platform::Manager::new).
///
/// ## Usage
/// ```
/// use btleplug::api::Manager as _;
/// use btleplug::platform::Manager;
/// # use std::error::Error;
///
/// # async fn example() -> Result<(), Box<dyn Error>> {
/// let manager = Manager::new().await?;
/// let adapter_list = manager.adapters().await?;
/// if adapter_list.is_empty() {
///    eprintln!("No Bluetooth adapters");
/// }
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait Manager {
    /// The concrete type of the [`Central`] implementation.
    type Adapter: Central;

    /// Get a list of all Bluetooth adapters on the system. Each adapter implements [`Central`].
    async fn adapters(&self) -> Result<Vec<Self::Adapter>>;
}
