use async_trait::async_trait;
use bluez_async::{
    BluetoothEvent, BluetoothSession, CharacteristicEvent, CharacteristicFlags, CharacteristicId,
    CharacteristicInfo, DescriptorInfo, DeviceId, DeviceInfo, MacAddress, ServiceInfo,
    WriteOptions,
};
use futures::future::{join_all, ready};
use futures::stream::{Stream, StreamExt};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "serde")]
use serde_cr as serde;
use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::api::{
    self, AddressType, BDAddr, CharPropFlags, Characteristic, Descriptor, PeripheralProperties,
    Service, ValueNotification, WriteType,
};
use crate::{Error, Result};
pub use bluez_async::{
    LE_GATT_OBSERVATION_TIMEOUT, LeGattBearer, LeGattErrorStage, LeGattReadyToken, LeGattSnapshot,
    LeGattStatus,
};

// UBM patch (UBM_PATCHES.md #6): every GATT attribute is kept as its own
// instance, keyed by the ATT handle BlueZ encodes in its object path
// (`service%04x`, `char%04x`, `desc%04x`, BlueZ `src/gatt-client.c`).
// Upstream kept one attribute per UUID in `HashMap<Uuid, _>` maps, so
// same-UUID services, characteristics and descriptors collapsed into one.

#[derive(Clone, Debug)]
struct DescriptorInternal {
    handle: u64,
    info: DescriptorInfo,
}

#[derive(Clone, Debug)]
pub(super) struct CharacteristicInternal {
    handle: u64,
    pub(super) info: CharacteristicInfo,
    descriptors: Vec<DescriptorInternal>,
}

#[derive(Clone, Debug)]
pub(super) struct ServiceInternal {
    handle: u64,
    info: ServiceInfo,
    characteristics: Vec<CharacteristicInternal>,
    includes: Option<Vec<crate::api::IncludedService>>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct PublishedGatt {
    pub(super) services: Vec<ServiceInternal>,
    pub(super) accepted_token: Option<LeGattReadyToken>,
}

pub(super) fn publish_gatt_locked(
    current: &mut PublishedGatt,
    candidate: PublishedGatt,
) -> Result<()> {
    if let Some(accepted) = &current.accepted_token {
        let Some(proposed) = &candidate.accepted_token else {
            return Err(bluez_async::BluetoothError::LeGattProtocolError(
                "an unattested graph cannot replace an owner-pinned publication".into(),
            )
            .into());
        };
        // A clone may have completed its bracket before another clone's
        // newer publication. Compare under the same commit lock, not before
        // waiting for it. Unique owner replacement is never inferred here.
        if proposed.daemon_owner != accepted.daemon_owner
            || (proposed.attachment, proposed.revision) < (accepted.attachment, accepted.revision)
        {
            return Err(bluez_async::BluetoothError::LeGattTokenChanged {
                before: proposed.clone(),
                after: accepted.clone(),
            }
            .into());
        }
    }
    *current = candidate;
    Ok(())
}

#[cfg(test)]
fn publish_gatt(publication: &Mutex<PublishedGatt>, candidate: PublishedGatt) -> Result<()> {
    let mut current = publication.lock().map_err(Into::<Error>::into)?;
    publish_gatt_locked(&mut current, candidate)
}

/// The ATT handle BlueZ encodes in the last segment of a GATT object path
/// (`.../service0010` → `0x10`). `None` when the segment does not follow
/// BlueZ's naming.
pub(crate) fn handle_from_object_path(path: &str) -> Option<u64> {
    let segment = path.rsplit('/').next()?;
    let digits = segment
        .strip_prefix("service")
        .or_else(|| segment.strip_prefix("char"))
        .or_else(|| segment.strip_prefix("desc"))?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

fn object_handle(path: &str) -> Result<u64> {
    handle_from_object_path(path).ok_or_else(|| {
        Error::Other(format!("BlueZ GATT object path {path} carries no ATT handle").into())
    })
}

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PeripheralId(pub(crate) DeviceId);

impl Display for PeripheralId {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Implementation of [api::Peripheral](crate::api::Peripheral).
#[derive(Clone, Debug)]
pub struct Peripheral {
    pub(super) session: BluetoothSession,
    pub(super) device: DeviceId,
    mac_address: BDAddr,
    services: Arc<Mutex<PublishedGatt>>,
    pub(super) peer: Arc<super::peer_source::PeerSource>,
}

pub(super) fn get_characteristic<'a>(
    services: &'a [ServiceInternal],
    service_uuid: &Uuid,
    service_instance: u64,
    characteristic_uuid: &Uuid,
    characteristic_instance: u64,
) -> Result<&'a CharacteristicInternal> {
    services
        .iter()
        .find(|service| service.info.uuid == *service_uuid && service.handle == service_instance)
        .ok_or_else(|| {
            Error::Other(
                format!("Service with UUID {service_uuid} (handle {service_instance:#06x}) not found.")
                    .into(),
            )
        })?
        .characteristics
        .iter()
        .find(|characteristic| {
            characteristic.info.uuid == *characteristic_uuid
                && characteristic.handle == characteristic_instance
        })
        .ok_or_else(|| {
            Error::Other(
                format!(
                    "Characteristic with UUID {characteristic_uuid} (handle {characteristic_instance:#06x}) not found."
                )
                .into(),
            )
        })
}

pub(super) fn route_characteristic_id(
    graph: &PublishedGatt,
    characteristic: &Characteristic,
) -> Result<CharacteristicId> {
    Ok(get_characteristic(
        &graph.services,
        &characteristic.service_uuid,
        characteristic.service_instance,
        &characteristic.uuid,
        characteristic.instance,
    )?
    .info
    .id
    .clone())
}

impl Peripheral {
    pub fn acquire_reclaim(&self, binding: &crate::ubm_reclaim_graph_binding::GraphBinding, key: crate::ubm_reclaim_authority::GraphKey) -> std::result::Result<crate::ubm_reclaim_authority::PermitStatus, crate::ubm_reclaim_authority::AuthorityError> {
        self.peer.acquire_reclaim(binding, key)
    }
    pub fn commit_reclaim(&self, key: &crate::ubm_reclaim_authority::GraphKey) -> std::result::Result<crate::ubm_reclaim_authority::PermitStatus, crate::ubm_reclaim_authority::AuthorityError> {
        self.peer.commit_reclaim(key)
    }
    pub fn release_reclaim(&self, key: &crate::ubm_reclaim_authority::GraphKey) -> std::result::Result<crate::ubm_reclaim_authority::PermitStatus, crate::ubm_reclaim_authority::AuthorityError> {
        self.peer.release_reclaim(key)
    }
    pub fn forget_reclaim(&self, key: &crate::ubm_reclaim_authority::GraphKey) -> std::result::Result<(), crate::ubm_reclaim_authority::AuthorityError> {
        self.peer.forget_reclaim(key)
    }
    /// Nonrecycled private identities shared across this actual sender lifetime.
    pub fn allocate_le_reservation_id(&self) -> Result<u64> {
        Ok(self.session.allocate_le_reservation_id()?)
    }

    /// Metadata housekeeping only, after consuming the exact terminal receipt.
    pub async fn acknowledge_le_lease(&self, owner: &str, token: u64) -> Result<()> {
        Ok(self
            .session
            .acknowledge_le_lease(&self.device, owner, token)
            .await?)
    }

    /// Reserve sender ownership before any accepted LE connection effect.
    pub async fn reserve_le_lease(&self, owner: &str, reservation_id: u64) -> Result<u64> {
        Ok(self
            .session
            .reserve_le_lease(&self.device, owner, reservation_id)
            .await?)
    }

    /// Reconcile an original identity without acquiring any new connection.
    pub async fn recover_le_lease(&self, owner: &str, reservation_id: u64) -> Result<Option<u64>> {
        Ok(self
            .session
            .recover_le_lease(&self.device, owner, reservation_id)
            .await?)
    }

    /// Connect the exact retained reservation on its original daemon owner.
    pub async fn connect_le_lease(&self, owner: &str, token: u64) -> Result<u64> {
        let session = self.session.clone();
        let device = self.device.clone();
        let owner = owner.to_owned();
        self.peer.own_graph_operation(if token == 0 || !owner.starts_with(':') { super::peer_source::GraphOperationScope::Observation } else { super::peer_source::GraphOperationScope::SingleReplyEffect(Some(owner.clone())) }, async move {
            Ok(session.connect_le_lease(&device, &owner, token).await?)
        }).await
    }

    /// Preserve authoritative scope; lease retirement is not ACL disconnection.
    pub async fn release_le_lease(
        &self,
        owner: &str,
        token: u64,
        expected_generation: Option<u64>,
    ) -> Result<bluez_async::LeLeaseReleaseReceipt> {
        let session = self.session.clone();
        let device = self.device.clone();
        let owner = owner.to_owned();
        self.peer.own_classified_graph_operation(if token == 0 || !owner.starts_with(':') { super::peer_source::GraphOperationScope::Observation } else { super::peer_source::GraphOperationScope::SingleReplyEffect(Some(owner.clone())) }, async move {
            Ok(session.release_le_lease(&device, &owner, token, expected_generation).await?)
        }, super::peer_source::lease_release_settlement).await
    }

    /// Pin this peripheral's GATT calls to an explicitly attested BlueZ
    /// daemon epoch. No connection or subscription is created here.
    pub async fn with_le_owner(mut self, owner: &str) -> Result<Self> {
        self.session = self.session.with_le_owner(owner).await?;
        Ok(self)
    }

    /// Strict LE-only acquisition; never invokes Device1.Connect.
    pub async fn connect_le(&self, owner: &str) -> Result<()> {
        let session = self.session.clone();
        let device = self.device.clone();
        let owner = owner.to_owned();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(Some(owner.clone())), async move {
            session.connect_le(&device, &owner).await?;
            Ok(())
        }).await
    }

    /// Retryable LE-only release of accepted work on the same daemon epoch.
    pub async fn disconnect_le(&self, owner: &str) -> Result<()> {
        let session = self.session.clone();
        let device = self.device.clone();
        let owner = owner.to_owned();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(Some(owner.clone())), async move {
            session.disconnect_le(&device, &owner).await?;
            Ok(())
        }).await
    }

    /// Read the current daemon answer on this peripheral's strict owner.
    pub async fn le_gatt_snapshot(&self) -> Result<LeGattSnapshot> {
        let owner = self.session.attested_le_owner().ok_or_else(|| {
            Error::NotSupported(
                "LE GATT snapshot requires an explicitly attested daemon owner".into(),
            )
        })?;
        Ok(self.session.le_gatt_snapshot(&self.device, owner).await?)
    }

    /// The token accepted with the last successfully published complete graph.
    /// Shared by clones. No async work or new radio ownership is performed.
    pub fn accepted_le_gatt_ready_token(&self) -> Result<Option<LeGattReadyToken>> {
        Ok(self
            .services
            .lock()
            .map_err(Into::<Error>::into)?
            .accepted_token
            .clone())
    }

    /// Capture the exact current characteristic path for retained notification
    /// cleanup. The returned cleanup-only peripheral has an independent graph;
    /// later publication on the original peripheral cannot retarget its STOP.
    /// No discovery, connection or notification is created here.
    pub fn notification_cleanup_peripheral(&self, characteristic: &Characteristic) -> Result<Self> {
        let publication = self.services.lock().map_err(Into::<Error>::into)?;
        let selected = get_characteristic(
            &publication.services,
            &characteristic.service_uuid,
            characteristic.service_instance,
            &characteristic.uuid,
            characteristic.instance,
        )?;
        let service = publication
            .services
            .iter()
            .find(|service| service.info.id == selected.info.id.service())
            .ok_or_else(|| Error::Other("Selected characteristic service is absent".into()))?;
        let mut retained_service = service.clone();
        retained_service.characteristics = vec![selected.clone()];
        let mut retained = self.clone();
        retained.services = Arc::new(Mutex::new(PublishedGatt {
            services: vec![retained_service],
            accepted_token: publication.accepted_token.clone(),
        }));
        Ok(retained)
    }

    #[cfg(test)]
    pub(crate) fn new(session: BluetoothSession, device: DeviceInfo) -> Self {
        let registry = super::peer_source::PeerRegistry::default();
        Self::new_shared(session, device, &registry).expect("fresh peer registry has capacity")
    }

    pub(crate) fn new_shared(
        session: BluetoothSession,
        device: DeviceInfo,
        registry: &super::peer_source::PeerRegistry,
    ) -> Result<Self> {
        let peer = registry.get(&device.id)?;
        Ok(Peripheral {
            session,
            device: device.id,
            mac_address: device.mac_address.into(),
            services: peer.services.clone(),
            peer,
        })
    }

    fn characteristic_info(&self, characteristic: &Characteristic) -> Result<CharacteristicInfo> {
        let services = self.services.lock().map_err(Into::<Error>::into)?;
        get_characteristic(
            &services.services,
            &characteristic.service_uuid,
            characteristic.service_instance,
            &characteristic.uuid,
            characteristic.instance,
        )
        .map(|c| &c.info)
        .cloned()
    }

    fn descriptor_info(&self, descriptor: &Descriptor) -> Result<DescriptorInfo> {
        let services = self.services.lock().map_err(Into::<Error>::into)?;
        let characteristic = get_characteristic(
            &services.services,
            &descriptor.service_uuid,
            descriptor.service_instance,
            &descriptor.characteristic_uuid,
            descriptor.characteristic_instance,
        )?;
        characteristic
            .descriptors
            .iter()
            .find(|entry| entry.info.uuid == descriptor.uuid && entry.handle == descriptor.instance)
            .map(|entry| entry.info.clone())
            .ok_or_else(|| {
                Error::Other(
                    format!(
                        "Descriptor with UUID {} (handle {:#06x}) not found.",
                        descriptor.uuid, descriptor.instance
                    )
                    .into(),
                )
            })
    }

    async fn device_info(&self) -> Result<DeviceInfo> {
        Ok(self.session.get_device_info(&self.device).await?)
    }
}

#[async_trait]
impl api::Peripheral for Peripheral {
    fn id(&self) -> PeripheralId {
        PeripheralId(self.device.to_owned())
    }

    fn address(&self) -> BDAddr {
        self.mac_address
    }

    fn mtu(&self) -> u16 {
        // UBM patch (UBM_PATCHES.md #6): upstream unwrapped the first
        // characteristic's `MTU`, which BlueZ may withhold (a panic). The
        // first characteristic that reports one answers.
        let services = self.services.lock().unwrap();
        services
            .services
            .iter()
            .flat_map(|service| service.characteristics.iter())
            .find_map(|characteristic| characteristic.info.mtu)
            .unwrap_or(api::DEFAULT_MTU_SIZE)
    }

    async fn properties(&self) -> Result<Option<PeripheralProperties>> {
        let device_info = self.device_info().await?;
        Ok(Some(PeripheralProperties {
            address: device_info.mac_address.into(),
            address_type: Some(device_info.address_type.into()),
            local_name: device_info.alias.or(device_info.name.clone()),
            advertisement_name: device_info.name,
            tx_power_level: device_info.tx_power,
            rssi: device_info.rssi,
            manufacturer_data: device_info.manufacturer_data,
            service_data: device_info.service_data,
            services: device_info.services,
            class: device_info.class,
        }))
    }

    fn services(&self) -> BTreeSet<Service> {
        self.services
            .lock()
            .unwrap()
            .services
            .iter()
            .map(|service| service.into())
            .collect()
    }

    async fn is_connected(&self) -> Result<bool> {
        let device_info = self.device_info().await?;
        Ok(device_info.connected)
    }

    async fn connect(&self) -> Result<()> {
        let session = self.session.clone();
        let device = self.device.clone();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
            session.connect(&device).await?;
            Ok(())
        }).await
    }

    async fn disconnect(&self) -> Result<()> {
        let session = self.session.clone();
        let device = self.device.clone();
        let peer = self.peer.clone();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
            let watch = peer.current_watch();
            session.disconnect(&device).await?;
            if let Some(watch) = watch { peer.close_watch(watch); }
            Ok(())
        }).await
    }

    async fn discover_services(&self) -> Result<()> {
        let peripheral = self.clone();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Observation, async move {
        let peripheral = &peripheral;
        // UBM patch (UBM_PATCHES.md #6): every characteristic and descriptor
        // instance is kept (upstream kept the first of each UUID), and a
        // descriptor listing that fails fails the discovery (upstream
        // replaced it with an empty list).
        let watch_revision = peripheral
            .peer
            .ensure_watch(&peripheral.session, &peripheral.device)
            .await
            .map_err(|error| Error::Other(format!("BlueZ peer observer: {error}").into()))?;
        let before = if let Some(owner) = peripheral.session.attested_le_owner() {
            Some(
                peripheral.session
                    .await_le_gatt_ready(&peripheral.device, owner)
                    .await?,
            )
        } else {
            None
        };
        let mut services_internal = Vec::new();
        let services = peripheral.session.get_services(&peripheral.device).await?;
        for service in &services {
            let service_handle = object_handle(&service.id.to_string())?;
            let includes = service
                .includes
                .as_ref()
                .map(|references| {
                    references
                        .iter()
                        .map(|id| {
                            let target = services
                                .iter()
                                .find(|candidate| candidate.id == *id)
                                .ok_or_else(|| {
                                    Error::Other(
                                        format!(
                                            "included service {id} is absent from the current graph"
                                        )
                                        .into(),
                                    )
                                })?;
                            Ok(crate::api::IncludedService {
                                uuid: target.uuid,
                                instance: object_handle(&target.id.to_string())?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?;
            let characteristics = peripheral.session.get_characteristics(&service.id).await?;
            let characteristics = join_all(characteristics.into_iter().map(|info| async move {
                let handle = object_handle(&info.id.to_string())?;
                let descriptors = peripheral
                    .session
                    .get_descriptors(&info.id)
                    .await?
                    .into_iter()
                    .map(|descriptor| {
                        Ok(DescriptorInternal {
                            handle: object_handle(&descriptor.id.to_string())?,
                            info: descriptor,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok::<_, Error>(CharacteristicInternal {
                    handle,
                    info,
                    descriptors,
                })
            }))
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
            services_internal.push(ServiceInternal {
                handle: service_handle,
                info: service.clone(),
                characteristics,
                includes,
            });
        }
        if let Some(before) = &before {
            // Never wait/retry the publication bracket: the candidate was read
            // under THIS token, not a later successful rediscovery.
            let after = peripheral.le_gatt_snapshot().await?.ready_token()?;
            if &after != before {
                return Err(bluez_async::BluetoothError::LeGattTokenChanged {
                    before: before.clone(),
                    after,
                }
                .into());
            }
        }
        // Graph and token are committed together; failed parsing/RPC/brackets
        // leave the prior publication untouched. No await under this lock.
        peripheral.peer.commit_graph(
            watch_revision,
            PublishedGatt {
                services: services_internal,
                accepted_token: before,
            },
        )
        }).await
    }

    async fn write(
        &self,
        characteristic: &Characteristic,
        data: &[u8],
        write_type: WriteType,
    ) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        let options = WriteOptions {
            write_type: Some(write_type.into()),
            ..Default::default()
        };
        let session = self.session.clone();
        let id = characteristic_info.id.clone();
        let data = data.to_vec();
        if let Some(daemon) = session.notification_daemon_owner().filter(|owner| owner.starts_with(':')) {
            let scope = super::peer_source::GraphOperationScope::SingleReplyEffect(Some(daemon.clone()));
            self.peer.own_graph_operation(scope, async move {
                session.start_characteristic_write(&daemon, &id, data, options).await
                    .map_err(|error| Error::Platform(crate::PlatformError::bluez_dbus(error.name(), error.message())))?;
                Ok(())
            }).await
        } else {
            // An unpinned well-known-name call cannot be attributed to a
            // particular daemon if its result is indeterminate.
            self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
                session.write_characteristic_value_with_options(&id, data, options).await?;
                Ok(())
            }).await
        }
    }

    async fn read(&self, characteristic: &Characteristic) -> Result<Vec<u8>> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        Ok(self
            .session
            .read_characteristic_value(&characteristic_info.id)
            .await?)
    }

    async fn subscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        let session = self.session.clone();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
            session.start_notify(&characteristic_info.id).await?;
            Ok(())
        }).await
    }

    async fn unsubscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        let session = self.session.clone();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
            session.stop_notify(&characteristic_info.id).await?;
            Ok(())
        }).await
    }

    async fn notifications(&self) -> Result<Pin<Box<dyn Stream<Item = ValueNotification> + Send>>> {
        let device_id = self.device.clone();
        let events = self.session.device_event_stream(&device_id).await?;
        let services = self.services.clone();
        Ok(Box::pin(events.filter_map(move |event| {
            ready(value_notification(event, &device_id, services.clone()))
        })))
    }

    async fn read_rssi(&self) -> Result<i16> {
        let device_info = self.device_info().await?;
        device_info.rssi.ok_or(Error::NotConnected)
    }

    async fn write_descriptor(&self, descriptor: &Descriptor, data: &[u8]) -> Result<()> {
        let descriptor_info = self.descriptor_info(descriptor)?;
        let session = self.session.clone();
        let id = descriptor_info.id.clone();
        let data = data.to_vec();
        self.peer.own_graph_operation(super::peer_source::GraphOperationScope::Effect(None), async move {
            session.write_descriptor_value(&id, data).await?;
            Ok(())
        }).await
    }

    async fn read_descriptor(&self, descriptor: &Descriptor) -> Result<Vec<u8>> {
        let descriptor_info = self.descriptor_info(descriptor)?;
        Ok(self
            .session
            .read_descriptor_value(&descriptor_info.id)
            .await?)
    }
}

pub(super) fn value_notification(
    event: BluetoothEvent,
    device_id: &DeviceId,
    services: Arc<Mutex<PublishedGatt>>,
) -> Option<ValueNotification> {
    let services = services.lock().unwrap();
    value_notification_from_graph(event, device_id, &services)
}

pub(super) fn value_notification_from_graph(
    event: BluetoothEvent,
    device_id: &DeviceId,
    services: &PublishedGatt,
) -> Option<ValueNotification> {
    match event {
        BluetoothEvent::Characteristic {
            id,
            event: CharacteristicEvent::Value { value },
        } if id.service().device() == *device_id => {
            let (charac, service) = find_characteristic_by_id(&services.services, id.clone())?;
            Some(ValueNotification {
                uuid: charac.info.uuid,
                instance: charac.handle,
                service_uuid: service.info.uuid,
                service_instance: service.handle,
                value,
                source_failure: None,
                receipt: None,
                lost_before: 0,
            })
        }
        _ => None,
    }
}

fn find_characteristic_by_id(
    services: &[ServiceInternal],
    characteristic_id: CharacteristicId,
) -> Option<(&CharacteristicInternal, &ServiceInternal)> {
    for service in services {
        for characteristic in &service.characteristics {
            if characteristic.info.id == characteristic_id {
                return Some((characteristic, service));
            }
        }
    }
    None
}

impl From<WriteType> for bluez_async::WriteType {
    fn from(write_type: WriteType) -> Self {
        match write_type {
            WriteType::WithoutResponse => bluez_async::WriteType::WithoutResponse,
            WriteType::WithResponse => bluez_async::WriteType::WithResponse,
        }
    }
}

impl From<MacAddress> for BDAddr {
    fn from(mac_address: MacAddress) -> Self {
        <[u8; 6]>::into(mac_address.into())
    }
}

impl From<DeviceId> for PeripheralId {
    fn from(device_id: DeviceId) -> Self {
        PeripheralId(device_id)
    }
}

impl From<bluez_async::AddressType> for AddressType {
    fn from(address_type: bluez_async::AddressType) -> Self {
        match address_type {
            bluez_async::AddressType::Public => AddressType::Public,
            bluez_async::AddressType::Random => AddressType::Random,
        }
    }
}

fn make_descriptor(
    descriptor: &DescriptorInternal,
    characteristic: &CharacteristicInternal,
    service: &ServiceInternal,
) -> Descriptor {
    Descriptor {
        uuid: descriptor.info.uuid,
        instance: descriptor.handle,
        characteristic_uuid: characteristic.info.uuid,
        characteristic_instance: characteristic.handle,
        service_uuid: service.info.uuid,
        service_instance: service.handle,
    }
}

fn make_characteristic(
    characteristic: &CharacteristicInternal,
    service: &ServiceInternal,
) -> Characteristic {
    Characteristic {
        uuid: characteristic.info.uuid,
        instance: characteristic.handle,
        properties: characteristic.info.flags.into(),
        descriptors: characteristic
            .descriptors
            .iter()
            .map(|descriptor| make_descriptor(descriptor, characteristic, service))
            .collect(),
        service_uuid: service.info.uuid,
        service_instance: service.handle,
    }
}

impl From<&ServiceInternal> for Service {
    fn from(service: &ServiceInternal) -> Self {
        Service {
            uuid: service.info.uuid,
            instance: service.handle,
            primary: Some(service.info.primary),
            included_services: service.includes.clone(),
            characteristics: service
                .characteristics
                .iter()
                .map(|characteristic| make_characteristic(characteristic, service))
                .collect(),
        }
    }
}

impl From<CharacteristicFlags> for CharPropFlags {
    fn from(flags: CharacteristicFlags) -> Self {
        let mut result = CharPropFlags::default();
        if flags.contains(CharacteristicFlags::BROADCAST) {
            result.insert(CharPropFlags::BROADCAST);
        }
        if flags.contains(CharacteristicFlags::READ) {
            result.insert(CharPropFlags::READ);
        }
        if flags.contains(CharacteristicFlags::WRITE_WITHOUT_RESPONSE) {
            result.insert(CharPropFlags::WRITE_WITHOUT_RESPONSE);
        }
        if flags.contains(CharacteristicFlags::WRITE) {
            result.insert(CharPropFlags::WRITE);
        }
        if flags.contains(CharacteristicFlags::NOTIFY) {
            result.insert(CharPropFlags::NOTIFY);
        }
        if flags.contains(CharacteristicFlags::INDICATE) {
            result.insert(CharPropFlags::INDICATE);
        }
        if flags.contains(CharacteristicFlags::SIGNED_WRITE) {
            result.insert(CharPropFlags::AUTHENTICATED_SIGNED_WRITES);
        }
        if flags.contains(CharacteristicFlags::EXTENDED_PROPERTIES) {
            result.insert(CharPropFlags::EXTENDED_PROPERTIES);
        }
        result
    }
}

#[cfg(test)]
mod ubm_instance_tests {
    #[test]
    fn gatt_hex_suffix_is_preserved_after_exact_prefix() {
        for prefix in ["service", "char", "desc"] {
            for (suffix, expected) in [
                ("0001", 1),
                ("a001", 0xa001),
                ("abcd", 0xabcd),
                ("ffff", 0xffff),
            ] {
                assert_eq!(
                    super::handle_from_object_path(&format!(
                        "/org/bluez/hci0/dev_AA/{prefix}{suffix}"
                    )),
                    Some(expected)
                );
            }
        }
        for segment in [
            "a001",
            "unknowna001",
            "service",
            "charxyz",
            "desc-1",
            "service+a001",
        ] {
            assert_eq!(
                super::handle_from_object_path(&format!("/org/bluez/hci0/dev_AA/{segment}")),
                None
            );
        }
        assert_ne!(
            super::handle_from_object_path("/char0001"),
            super::handle_from_object_path("/chara001")
        );
    }

    use super::handle_from_object_path;

    #[test]
    fn bluez_object_paths_carry_att_handles() {
        assert_eq!(
            handle_from_object_path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/service0010"),
            Some(0x10)
        );
        assert_eq!(
            handle_from_object_path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/service0010/char002a"),
            Some(0x2a)
        );
        assert_eq!(
            handle_from_object_path(
                "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/service0010/char002a/desc002c"
            ),
            Some(0x2c)
        );
        assert_eq!(handle_from_object_path("/org/bluez/nohandle"), None);
    }
}

#[cfg(test)]
#[path = "le_gatt_tests.rs"]
pub(in crate::bluez) mod le_gatt_tests;
