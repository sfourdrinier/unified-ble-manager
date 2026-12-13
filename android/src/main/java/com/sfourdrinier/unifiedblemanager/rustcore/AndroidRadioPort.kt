// android/src/main/java/com/sfourdrinier/unifiedblemanager/rustcore/AndroidRadioPort.kt

package com.sfourdrinier.unifiedblemanager.rustcore

import com.sfourdrinier.unifiedblemanager.radio.GattConnectAttempt
import com.sfourdrinier.unifiedblemanager.radio.AndroidNativeGraphIdentity
import com.sfourdrinier.unifiedblemanager.radio.AndroidOrderedAdmission
import com.ubm.core.MobileCoreBridge

internal data class ScopedGattGraph(val identity: AndroidNativeGraphIdentity, val services: List<GattServiceNode>)
/** Assigns identity before native start, including synchronous callbacks. */
internal interface ScanIdentityRadioPort {
  fun startScanWithIdentity(serviceUuids: List<String>, deviceAddresses: List<String>, mode: Int, callbackType: Int,
                            legacy: Boolean, reportDelayMs: Long, phy: Int?, scanIdentity: String)
}
internal interface ScopedDiscoveryPort {
  fun discoverScoped(peerId: String, onResult: (Result<ScopedGattGraph>) -> Unit): Long
}
internal interface OrderedPhysicalPort {
  fun setOrderedNotification(instance: CharacteristicInstance, enable: Boolean, mode: String?, epoch: Long, admission: AndroidOrderedAdmission?,
                             onResult: (Result<Unit>) -> Unit): Long
}

/** Retryable receiver release and callbacks still executing in the owned driver. */
internal interface OwnerReceiverRetirementPort {
  fun retireReceivers(): OwnerReceiverRetirement
}
internal data class OwnerReceiverRetirement(val callbacks: Int, val failures: List<Throwable>)

/** Fence graph admission without discarding outstanding exact retirement receipts. */
internal interface OwnerGraphFencePort {
  fun fenceGraphOwner()
  fun graphOwnerStatus(): com.sfourdrinier.unifiedblemanager.radio.OwnedAndroidGattRadio.GraphOwnerStatus
}

/** Snapshot of this port incarnation's ordered stores, not an owner-wide retirement receipt. */
internal interface OwnerOrderedStoreSnapshotPort {
  fun orderedStoreSnapshot(): com.sfourdrinier.unifiedblemanager.radio.AndroidOrderedGroupOwner.StoreSnapshot
}

/**
 * The Android OS driver as the Rust radio adapter sees it: plain values and
 * callbacks, no `android.bluetooth` types. Production is [OwnedRadioPort]
 * over `OwnedAndroidGattRadio`; JVM tests script a fake. Every asynchronous
 * operation returns the driver's queue operation id (0 when the operation
 * is not queue-cancellable) and answers its callback exactly once.
 *
 * A failure the driver can classify is thrown or delivered as
 * [RadioPortFailure]; anything else is classified by
 * [RustRadioHostAdapter.classify].
 */
internal interface AndroidRadioPort {
  fun setEvents(events: RadioPortEvents)
  fun adapterState(): AdapterFacts

  /** Starts this port's Android scan; throws when the OS refuses. `mode`/`callbackType` are `ScanSettings` values. */
  fun startScan(serviceUuids: List<String>, deviceAddresses: List<String>, mode: Int, callbackType: Int,
                legacy: Boolean, reportDelayMs: Long, phy: Int?)
  /** Stops the scan; the returned failure keeps scan ownership for a retry. */
  fun stopScan(): Throwable?

  /** Whether the OS can establish a link on caller-chosen PHYs (`connectGatt(…, phy)`, API 26+). */
  fun supportsConnectPhy(): Boolean
  fun supportsSubrate(): Boolean

  /**
   * Opens the link; the outcome arrives through [RadioPortEvents.onConnection].
   * [phyMask] is `BluetoothDevice.PHY_LE_*_MASK` bits to establish the link on (0 = no
   * preference); the caller only passes one where [supportsConnectPhy] and never with [autoConnect].
   *
   * [attempt] identifies this request. The driver retains it for the link generation this connect
   * opens and hands it back with that generation's [RadioPortEvents.onConnection] observations, so
   * the caller settles the request on its own outcome and never on a prior generation's loss for
   * the same peer.
   */
  fun connect(peerId: String, autoConnect: Boolean, phyMask: Int, attempt: GattConnectAttempt)

  /** Releases the link; [onComplete] receives the teardown failure, or null once the OS confirmed. */
  fun disconnect(peerId: String, onComplete: (Throwable?) -> Unit)

  /** Withdraw only the named attempt. A proven pre-submission refusal completes with its failure;
   * a throw alone does not prove that a callback cannot still arrive. */
  fun cancelConnect(peerId: String, attempt: GattConnectAttempt, onComplete: (Throwable?) -> Unit)

  fun discover(peerId: String, onResult: (Result<List<GattServiceNode>>) -> Unit): Long

  /** The characteristic at [instance], or null when the path is not in the current database. */
  fun characteristic(instance: CharacteristicInstance): CharacteristicFacts?

  fun read(instance: CharacteristicInstance, onResult: (Result<ByteArray>) -> Unit): Long
  fun write(instance: CharacteristicInstance, value: ByteArray, withResponse: Boolean, onResult: (Result<Unit>) -> Unit): Long
  fun readDescriptor(descriptor: DescriptorInstance, onResult: (Result<ByteArray>) -> Unit): Long
  fun writeDescriptor(descriptor: DescriptorInstance, value: ByteArray, onResult: (Result<Unit>) -> Unit): Long

  /** `mode` is the exact CCCD mode to write (`notification`/`indication`); null when disabling. */
  fun setNotification(instance: CharacteristicInstance, enable: Boolean, mode: String?, epoch: Long?, onResult: (Result<Unit>) -> Unit): Long

  fun readMtu(peerId: String, onResult: (Result<Int?>) -> Unit): Long
  fun requestMtu(peerId: String, mtu: Int, onResult: (Result<Int>) -> Unit): Long
  fun readRssi(peerId: String, onResult: (Result<Int>) -> Unit): Long
  fun requestConnectionPriority(peerId: String, priority: String, onResult: (Result<Boolean>) -> Unit): Long
  fun requestSubrate(peerId: String, mode: String, onResult: (Result<Int>) -> Unit): Long
  fun readPhy(peerId: String, onResult: (Result<PhyFacts>) -> Unit): Long

  /** `tx`/`rx` are wire PHY names or null (no preference). The observation is null when the OS reported none. */
  fun requestPhy(peerId: String, tx: String?, rx: String?, onResult: (Result<PhyFacts?>) -> Unit): Long

  fun securityState(peerId: String): SecurityFacts

  /** `transport` is `auto`/`le`; the callback receives the terminal bond state. */
  fun createBond(peerId: String, transport: String, onResult: (Result<SecurityFacts>) -> Unit)

  fun bondedPeers(): List<BondedPeerFacts>
  fun connectedPeers(): List<ConnectedPeerFacts>
  fun resolvePeer(peerId: String): ConnectedPeerFacts?

  /** Cancels a queued/running driver operation; false when it is no longer cancellable. */
  fun cancel(operationId: Long): Boolean
}

/** Unsolicited OS facts from the driver. */
internal interface RadioPortEvents {
  fun onOrderedLinkFence(peerId: String, attempt: GattConnectAttempt?) {}
  fun onAdvertisement(advertisement: AdvertisementFacts)

  /**
   * A link observation. [attempt] is the connect request the observed generation was opened for,
   * or null when it was opened without one; an observation whose token is not the pending
   * request's own is a different generation's fact, never that request's outcome.
   */
  fun onConnection(peerId: String, connected: Boolean, gattStatus: Int, attempt: GattConnectAttempt?)
  fun onServicesChanged(peerId: String)
  fun onNotification(instance: CharacteristicInstance, epoch: Long, value: ByteArray, receipt: MobileCoreBridge.NotificationReceipt)
  fun onNotificationSourceFailed(instance: CharacteristicInstance, epoch: Long, failure: RadioFailure)
  fun onAdapterState(state: AdapterFacts)
  fun onScanFailed(errorCode: Int)
  /** A native callback can only stop the particular scan that emitted it. */
  fun onScanFailed(errorCode: Int, stop: () -> RadioScanStop) = onScanFailed(errorCode)
  fun onScanFailed(errorCode: Int, scanIdentity: String, stop: () -> RadioScanStop) = onScanFailed(errorCode, stop)
  fun onSecurity(peerId: String, security: SecurityFacts)
  fun onSecurityFailure(peerId: String?, error: Throwable)

  /** A platform fact the driver could not translate (never silently dropped). */
  fun onDropped(ingressClass: String, detail: String, count: Long = 1)
}

internal data class RadioScanStop(val stale: Boolean, val failure: Throwable?)

/** Failure kinds of the frozen radio interface (`docs/MOBILE_RUST_WIRE.md`). */
enum class RadioFailureKind(val wire: String) {
  NOT_CONNECTED("not-connected"),
  PEER_UNKNOWN("peer-unknown"),
  PATH_STALE("path-stale"),
  BUSY("busy"),
  PERMISSION_DENIED("permission-denied"),
  PERMISSION_RESTRICTED("permission-restricted"),
  PERMISSION_NOT_DETERMINED("permission-not-determined"),
  ADAPTER_OFF("adapter-off"),
  ADAPTER_UNAVAILABLE("adapter-unavailable"),
  ADAPTER_RESETTING("adapter-resetting"),
  GATT_STATUS("gatt-status"),
  CANCELLED("cancelled"),
  UNSUPPORTED("unsupported"),
  PLATFORM("platform")
}

/**
 * One failed request. [dispatched] is false only when the platform refused
 * before anything could reach the peer (a failed write then reports commit
 * `not-dispatched`); true whenever the request may have reached it.
 */
data class RadioFailure(
  val kind: RadioFailureKind,
  val gattStatus: Int?,
  val detail: String,
  val dispatched: Boolean = true,
  /** The platform's own named failure code, as legacy reported it (finding 133). */
  val nativeCode: String? = null
)

/** A failure the driver already classified; [nativeCode] is legacy's named code, if any. */
class RadioPortFailure(
  val kind: RadioFailureKind,
  detail: String,
  val gattStatus: Int? = null,
  cause: Throwable? = null,
  val nativeCode: String? = null
) : RuntimeException(detail, cause)

data class CharacteristicInstance(
  val peerId: String,
  val serviceUuid: String,
  val serviceOccurrence: Long,
  val characteristicUuid: String,
  val characteristicOccurrence: Long
)

data class DescriptorInstance(
  val characteristic: CharacteristicInstance,
  val descriptorUuid: String,
  val descriptorOccurrence: Long
)

/** `properties` are Android `BluetoothGattCharacteristic.PROPERTY_*` bits. */
data class CharacteristicFacts(val properties: Int, val hasCccd: Boolean)

data class GattDescriptorNode(val uuid: String)
data class GattCharacteristicNode(val uuid: String, val properties: Int, val descriptors: List<GattDescriptorNode>)
data class GattIncludedServiceNode(val uuid: String, val occurrence: Long)
data class GattServiceNode(
  val uuid: String,
  val characteristics: List<GattCharacteristicNode>,
  val primary: Boolean? = null,
  val includedServices: List<GattIncludedServiceNode>? = null
)

data class AdapterFacts(val availability: String, val authorization: String, val power: String, val safeReason: String?)

/** Wire strings of the frozen security vocabulary. */
data class SecurityFacts(
  val bond: String,
  val encryption: String,
  val authentication: String,
  val secureConnections: String,
  val pairingPossible: Boolean?
)

data class ConnectedPeerFacts(val peerId: String, val name: String?)

data class BondedPeerFacts(val peerId: String, val name: String?)

/** Wire PHY names (`le-1m`, `le-2m`, `le-coded`). */
data class PhyFacts(val tx: String, val rx: String)

data class AdvertisementFacts(
  val peerId: String,
  val address: String?,
  val localName: String?,
  val rssi: Int?,
  val txPower: Int?,
  val serviceUuids: List<String>,
  val manufacturerData: List<Pair<Int, ByteArray>>,
  val serviceData: List<Pair<String, ByteArray>>,
  val connectable: Boolean?,
  val solicitedServiceUuids: List<String>?,
  /** GAP Appearance (AD type 0x19); null when the advertisement did not carry it. */
  val appearance: Int? = null,
  /** The raw advertising record bytes (`ScanRecord.getBytes()`); null when not reported. */
  val rawRecord: ByteArray? = null,
  val cachedName: String? = null,
  val captureTimestampMs: Long? = null,
  /** Opaque physical scan identity; null only for legacy producers. */
  val scanIdentity: String? = null
)
