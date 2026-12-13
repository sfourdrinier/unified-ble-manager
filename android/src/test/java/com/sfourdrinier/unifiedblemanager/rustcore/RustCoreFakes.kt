// android/src/test/java/com/sfourdrinier/unifiedblemanager/rustcore/RustCoreFakes.kt

package com.sfourdrinier.unifiedblemanager.rustcore

import com.sfourdrinier.unifiedblemanager.presence.PresenceRestoredPeer
import com.sfourdrinier.unifiedblemanager.radio.GattConnectAttempt
import com.sfourdrinier.unifiedblemanager.radio.testNotificationReceipt
import com.ubm.core.MobileCoreBridge
import java.util.concurrent.Executor
import org.junit.Assert.assertEquals

internal fun RadioPortEvents.onNotification(instance: CharacteristicInstance, epoch: Long, value: ByteArray) =
  onNotification(instance, epoch, value, testNotificationReceipt)

/** Records every call the adapter/session layer makes into Rust, in order. */
class FakeCore : MobileCorePort {
  var recordingConfigure: (String) -> String = { "{\"ok\":true,\"value\":null}" }
  var recordingControl: (String, String, String, Int, Int) -> String = { _, _, _, _, _ -> "{\"ok\":true,\"value\":null}" }
  override fun continuationConfigureRecordingDirectory(path: String) = recordingConfigure(path)
  override fun continuationRecordingControl(operation: String, id: String, token: String, maxItems: Int, maxBytes: Int) = recordingControl(operation, id, token, maxItems, maxBytes)
  val calls = mutableListOf<String>()
  var status = MobileCoreBridge.STATUS_DELIVERED
  var ingressStatus = MobileCoreBridge.STATUS_ACCEPTED
  var installed = false
  var installCount = 0
  var installedRadio: MobileCoreBridge.RadioHost? = null
  var installedWake: MobileCoreBridge.WakeListener? = null
  var openRecord: (String) -> String = { owner -> "{\"sessionId\":7,\"owner\":\"$owner\"}" }
  var openFailure: RuntimeException? = null
  var invokeFailure: RuntimeException? = null
  val invokes = mutableListOf<Triple<Long, String, String>>()
  val callbacks = mutableListOf<MobileCoreBridge.InvokeCallback>()
  var drainAnswer = "{\"more\":false,\"records\":[]}"
  var continuationExecuteAnswer: ((String, String, MobileCoreBridge.InvokeCallback) -> Unit)? = null
  var continuationPrepareAnswer: ((Int, Int, MobileCoreBridge.InvokeCallback) -> Unit)? = null
  var continuationAcknowledgeAnswer: ((String, MobileCoreBridge.InvokeCallback) -> Unit)? = null
  var continuationBacklog = "{\"ok\":true,\"value\":null}"
  var continuationReplacementFailure: String? = null
  var continuationReserveAnswer: (String) -> String = { "{\"ok\":true,\"value\":{\"reservationToken\":\"reservation-1\"}}" }
  val declarationCalls = mutableListOf<String>()
  var continuationSeedAnswer: (String) -> String = { "{\"ok\":true,\"value\":{\"state\":\"seeded\"}}" }
  override fun continuationReserveDeclaration(declarationJson: String) = continuationReserveAnswer(declarationJson)
  override fun continuationCommitDeclaration(token: String): String { declarationCalls.add("commit:$token"); return "{\"ok\":true,\"value\":{\"state\":\"committed\"}}" }
  override fun continuationCancelDeclaration(token: String): String { declarationCalls.add("cancel:$token"); return "{\"ok\":true,\"value\":{\"state\":\"cancelled\"}}" }
  override fun continuationSeedDeclaration(declarationJson: String) = continuationSeedAnswer(declarationJson)

  override fun continuationExecute(peerId: String, declarationJson: String, callback: MobileCoreBridge.InvokeCallback) {
    val answer = continuationExecuteAnswer ?: error("no continuation execution answer configured")
    answer(peerId, declarationJson, callback)
  }

  override fun continuationPrepareClaim(maxItems: Int, maxBytes: Int, callback: MobileCoreBridge.InvokeCallback) {
    val answer = continuationPrepareAnswer ?: error("no continuation prepare answer configured")
    answer(maxItems, maxBytes, callback)
  }

  override fun continuationAcknowledgeClaim(claimToken: String, callback: MobileCoreBridge.InvokeCallback) {
    val answer = continuationAcknowledgeAnswer ?: error("no continuation acknowledgement answer configured")
    answer(claimToken, callback)
  }

  override fun continuationDescribeBacklog(callback: MobileCoreBridge.InvokeCallback) = callback.onResult(continuationBacklog)
  override fun continuationDeclarationReplacementFailure(declarationJson: String) = continuationReplacementFailure

  private fun record(entry: String): Int {
    calls.add(entry)
    return status
  }

  private fun ingress(entry: String): Int {
    calls.add(entry)
    return ingressStatus
  }

  override fun buildIdentityJson() = "{\"schema\":\"ubm-native-build-identity/1\"}"
  override fun contractRevision() = "C-UBM.test"
  override fun wireRevision() = "ubm-mobile-wire/3"

  override fun installHost(radio: MobileCoreBridge.RadioHost, wake: MobileCoreBridge.WakeListener, owner: String, adapterLabel: String) {
    installCount++
    installed = true
    installedRadio = radio
    installedWake = wake
  }

  override fun hostInstalled() = installed

  val openScopes = mutableListOf<String>()
  val releasedScopes = mutableListOf<String>()
  var scopeRelease = "{\"failures\":[],\"state\":\"released\"}"

  override fun openSession(owner: String, expectedWireRevision: String, backgroundScope: String): String {
    openFailure?.let { throw it }
    openScopes.add(backgroundScope)
    return openRecord(owner)
  }

  override fun releaseBackgroundScope(backgroundScope: String): String {
    releasedScopes.add(backgroundScope)
    return scopeRelease
  }

  override fun invoke(sessionId: Long, op: String, argsJson: String, callback: MobileCoreBridge.InvokeCallback) {
    invokeFailure?.let { throw it }
    invokes.add(Triple(sessionId, op, argsJson))
    callbacks.add(callback)
  }

  override fun drain(sessionId: Long, maxItems: Int, maxBytes: Int): String {
    calls.add("drain:$sessionId:$maxItems:$maxBytes")
    return drainAnswer
  }

  override fun completeUnit(requestId: Long) = record("unit:$requestId")
  override fun completeBytes(requestId: Long, value: ByteArray) = record("bytes:$requestId:${value.toList()}")
  override fun completeRead(requestId: Long, value: ByteArray, provenance: String) =
    record("read:$requestId:${value.toList()}:$provenance")
  override fun completeAdapter(requestId: Long, availability: String, authorization: String, power: String, safeReason: String?) =
    record("adapter:$requestId:$availability/$authorization/$power/$safeReason")

  override fun completeDiscovered(requestId: Long, levels: IntArray, uuids: Array<String>, occurrences: LongArray, properties: IntArray) =
    record("discovered:$requestId:" + levels.indices.joinToString(",") { "${levels[it]}/${uuids[it]}/${occurrences[it]}/${properties[it]}" })

  override fun completeNotifyEnabled(requestId: Long, delivery: String) = record("notify:$requestId:$delivery")
  override fun completeMtu(requestId: Long, mtu: Int) = record("mtu:$requestId:$mtu")
  override fun completeWriteLimits(requestId: Long, withResponse: Int, withoutResponse: Int) =
    record("writeLimits:$requestId:$withResponse:$withoutResponse")
  override fun completeRssi(requestId: Long, rssi: Int) = record("rssi:$requestId:$rssi")
  override fun completeAccepted(requestId: Long, accepted: Boolean) = record("accepted:$requestId:$accepted")
  override fun completeSubrateStatus(requestId: Long, status: Int) = record("subrateStatus:$requestId:$status")
  override fun completePhy(requestId: Long, tx: String, rx: String) = record("phy:$requestId:$tx/$rx")
  override fun completePhyRequest(requestId: Long, accepted: Boolean, tx: String?, rx: String?) =
    record("phy-request:$requestId:$accepted:$tx/$rx")

  override fun completeSecurity(requestId: Long, security: SecurityFacts) = record("security:$requestId:$security")
  override fun completeResolvedPeer(requestId: Long, peerId: String?, name: String?) = record("resolved:$requestId:$peerId:$name")
  override fun completeConnectedPeers(requestId: Long, peerIds: Array<String>, names: Array<String?>) =
    record("connected-peers:$requestId:${peerIds.toList()}:${names.toList()}")
  override fun completeBondedPeers(requestId: Long, peerIds: Array<String>, names: Array<String?>) =
    record("bonded:$requestId:${peerIds.toList()}:${names.toList()}")

  override fun completeLease(requestId: Long, leaseId: String) = record("lease:$requestId:$leaseId")
  override fun completeCompanionList(
    requestId: Long,
    associationIds: LongArray,
    peerIds: Array<String?>,
    displayNames: Array<String?>
  ) = record("companion-list:$requestId:${associationIds.toList()}:${peerIds.toList()}:${displayNames.toList()}")
  override fun completeCompanion(
    requestId: Long,
    associationId: Long,
    peerId: String?,
    displayName: String?,
    alreadyAssociated: Boolean
  ) = record("companion:$requestId:$associationId:$peerId:$displayName:$alreadyAssociated")

  override fun completeClosed(requestId: Long, failures: List<CloseFailure>) =
    record("closed:$requestId:${failures.map { "${it.instance.characteristicUuid}=${it.detail}" }.sorted()}")

  val failures = mutableMapOf<Long, RadioFailure>()

  override fun completeFailure(requestId: Long, failure: RadioFailure) =
    failures.put(requestId, failure).let { record("failure:$requestId:${failure.kind.wire}:${failure.gattStatus}") }

  /** Ordered enables retain an activation receipt even when no native write ran. */
  val orderedEnableReleases = mutableMapOf<Long, RadioFailure>()

  override fun completeOrderedEnableReleased(requestId: Long, failure: RadioFailure) =
    orderedEnableReleases.put(requestId, failure).let {
      record("ordered-enable-released:$requestId:${failure.kind.wire}:${failure.gattStatus}")
    }

  val advertisements = mutableListOf<AdvertisementFacts>()
  val connectionGenerationIngress = mutableListOf<Triple<String, String, Boolean>>()

  override fun ingestAdvertisement(advertisement: AdvertisementFacts) =
    advertisements.add(advertisement).let { ingress("adv:${advertisement.peerId}") }
  override fun ingestConnection(peerId: String, connected: Boolean, status: Int?) = ingress("link:$peerId:$connected:$status")
  override fun ingestConnectionForGeneration(
    peerId: String,
    expectedGeneration: String,
    connected: Boolean,
    status: Int?
  ): Int {
    connectionGenerationIngress.add(Triple(peerId, expectedGeneration, connected))
    return ingress("link:$peerId:$connected:$status")
  }
  override fun ingestServicesChanged(peerId: String) = ingress("services-changed:$peerId")
  override fun ingestNotification(instance: CharacteristicInstance, epoch: Long, value: ByteArray, receipt: MobileCoreBridge.NotificationReceipt) =
    ingress("value:${instance.peerId}:${instance.characteristicUuid}#${instance.characteristicOccurrence}:$epoch:${value.toList()}")

  override fun ingestNotificationSourceFailed(instance: CharacteristicInstance, epoch: Long, failure: RadioFailure) =
    ingress("notification-source-failed:${instance.peerId}:${instance.characteristicUuid}#${instance.characteristicOccurrence}:$epoch:${failure.kind.wire}:${failure.gattStatus}:${failure.nativeCode}")

  override fun ingestAdapterState(state: AdapterFacts) = ingress("adapter-state:${state.power}")
  override fun ingestScanFailed(detail: String) = ingress("scan-failed:$detail")
  override fun ingestScanFailed(detail: String, scanIdentity: String, errorCode: Int) = ingress("scan-failed:$detail:$scanIdentity:$errorCode")
  override fun ingestSecurity(peerId: String, security: SecurityFacts) = ingress("security-changed:$peerId:${security.bond}")
  override fun ingestSecurityFailure(peerId: String?, failure: RadioFailure, encryptionStatus: Int?) =
    ingress("security-failed:$peerId:${failure.kind.wire}:$encryptionStatus")
  override fun ingestDropped(ingressClass: String, detail: String) = ingress("dropped:$ingressClass")
  override fun ingestDroppedCount(ingressClass: String, detail: String, count: Long) = ingress("dropped:$ingressClass:$count")
  override fun ingestRestored(peers: List<PresenceRestoredPeer>) =
    ingress(peers.joinToString(",") { "restored:${it.peerId}:${it.connected}" })
}

/** Scripted OS driver: records calls; tests answer callbacks explicitly. */
internal class FakeRadio : AndroidRadioPort {
  private var installedEvents: RadioPortEvents? = null
  val events: RadioPortEvents get() = installedEvents ?: throw AssertionError("adapter did not install events")
  val calls = mutableListOf<String>()
  var adapter = AdapterFacts("available", "granted", "on", null)
  var startScanFailure: Throwable? = null
  var stopScanFailure: Throwable? = null
  var connectFailure: Throwable? = null
  val characteristics = mutableMapOf<CharacteristicInstance, CharacteristicFacts>()
  val pending = mutableMapOf<String, (Result<Any?>) -> Unit>()
  var disconnectAnswer: Throwable? = null
  var cancellable = true
  var nextOperation = 100L
  val cancelled = mutableListOf<Long>()
  val operations = mutableMapOf<Long, String>()
  var services: List<GattServiceNode> = emptyList()
  var security = SecurityFacts("bonded", "unsupported", "unsupported", "unsupported", true)
  var bonded = listOf(BondedPeerFacts("AA:BB:CC:DD:EE:FF", "Polar H10"), BondedPeerFacts("11:22:33:44:55:66", null))

  override fun setEvents(events: RadioPortEvents) {
    installedEvents = events
  }

  override fun adapterState() = adapter

  override fun startScan(serviceUuids: List<String>, deviceAddresses: List<String>, mode: Int, callbackType: Int,
                         legacy: Boolean, reportDelayMs: Long, phy: Int?) {
    val options = if (reportDelayMs != 0L || phy != null) ":batch=$reportDelayMs:phy=$phy" else ""
    calls.add("startScan:$serviceUuids:$deviceAddresses:$mode:$callbackType:$legacy$options")
    startScanFailure?.let { throw it }
  }

  override fun stopScan(): Throwable? {
    calls.add("stopScan")
    return stopScanFailure
  }

  var connectPhySupported = true
  var subrateSupported = false
  override fun supportsSubrate(): Boolean = subrateSupported

  override fun supportsConnectPhy(): Boolean = connectPhySupported

  /** The attempt token of the latest `connect` per peer (what a real driver retains for that generation). */
  val attempts = mutableMapOf<String, GattConnectAttempt>()

  override fun connect(peerId: String, autoConnect: Boolean, phyMask: Int, attempt: GattConnectAttempt) {
    calls.add(if (phyMask == 0) "connect:$peerId:$autoConnect" else "connect:$peerId:$autoConnect:phy=$phyMask")
    attempts[peerId] = attempt
    connectFailure?.let { throw it }
  }

  override fun disconnect(peerId: String, onComplete: (Throwable?) -> Unit) {
    calls.add("disconnect:$peerId")
    onComplete(disconnectAnswer)
  }

  override fun cancelConnect(peerId: String, attempt: GattConnectAttempt, onComplete: (Throwable?) -> Unit) {
    disconnect(peerId, onComplete)
  }

  private fun <T> park(name: String, onResult: (Result<T>) -> Unit): Long {
    calls.add(name)
    @Suppress("UNCHECKED_CAST")
    pending[name] = { result -> onResult(result as Result<T>) }
    val id = nextOperation++
    operations[id] = name
    return id
  }

  /** Answers the parked driver call [name]. */
  fun answer(name: String, result: Result<Any?>) {
    val callback = pending.remove(name) ?: throw AssertionError("no parked call $name; parked=${pending.keys}")
    callback(result)
  }

  override fun discover(peerId: String, onResult: (Result<List<GattServiceNode>>) -> Unit): Long =
    park<List<GattServiceNode>>("discover:$peerId", onResult)

  override fun characteristic(instance: CharacteristicInstance): CharacteristicFacts? = characteristics[instance]

  override fun read(instance: CharacteristicInstance, onResult: (Result<ByteArray>) -> Unit): Long =
    park("read:${instance.characteristicUuid}", onResult)

  override fun write(instance: CharacteristicInstance, value: ByteArray, withResponse: Boolean, onResult: (Result<Unit>) -> Unit): Long =
    park("write:${instance.characteristicUuid}:${value.toList()}:$withResponse", onResult)

  override fun readDescriptor(descriptor: DescriptorInstance, onResult: (Result<ByteArray>) -> Unit): Long =
    park("readDescriptor:${descriptor.descriptorUuid}#${descriptor.descriptorOccurrence}", onResult)

  override fun writeDescriptor(descriptor: DescriptorInstance, value: ByteArray, onResult: (Result<Unit>) -> Unit): Long =
    park("writeDescriptor:${descriptor.descriptorUuid}:${value.toList()}", onResult)

  val notificationEpochs = mutableListOf<Pair<Boolean, Long?>>()

  override fun setNotification(instance: CharacteristicInstance, enable: Boolean, mode: String?, epoch: Long?, onResult: (Result<Unit>) -> Unit): Long {
    notificationEpochs.add(enable to epoch)
    return park("notify:${instance.characteristicUuid}:$enable:$mode", onResult)
  }

  override fun readMtu(peerId: String, onResult: (Result<Int?>) -> Unit): Long = park("readMtu:$peerId", onResult)
  override fun requestMtu(peerId: String, mtu: Int, onResult: (Result<Int>) -> Unit): Long = park("requestMtu:$peerId:$mtu", onResult)
  override fun readRssi(peerId: String, onResult: (Result<Int>) -> Unit): Long = park("readRssi:$peerId", onResult)
  override fun requestConnectionPriority(peerId: String, priority: String, onResult: (Result<Boolean>) -> Unit): Long =
    park("priority:$peerId:$priority", onResult)
  override fun requestSubrate(peerId: String, mode: String, onResult: (Result<Int>) -> Unit): Long =
    park("subrate:$peerId:$mode", onResult)

  override fun readPhy(peerId: String, onResult: (Result<PhyFacts>) -> Unit): Long = park("readPhy:$peerId", onResult)
  override fun requestPhy(peerId: String, tx: String?, rx: String?, onResult: (Result<PhyFacts?>) -> Unit): Long =
    park("requestPhy:$peerId:$tx:$rx", onResult)

  override fun securityState(peerId: String): SecurityFacts {
    calls.add("securityState:$peerId")
    return security
  }

  override fun createBond(peerId: String, transport: String, onResult: (Result<SecurityFacts>) -> Unit) {
    park("createBond:$peerId:$transport", onResult)
  }

  var connectedDirectory = emptyList<ConnectedPeerFacts>()
  override fun resolvePeer(peerId: String): ConnectedPeerFacts? = connectedDirectory.firstOrNull { it.peerId == peerId }
  override fun connectedPeers(): List<ConnectedPeerFacts> { calls.add("connectedPeers"); return connectedDirectory }

  override fun bondedPeers(): List<BondedPeerFacts> {
    calls.add("bondedPeers")
    return bonded
  }

  override fun cancel(operationId: Long): Boolean {
    cancelled.add(operationId)
    if (!cancellable) return false
    val name = operations[operationId] ?: return false
    pending.remove(name)?.invoke(Result.failure(IllegalStateException("GATT operation was cancelled")))
    return true
  }
}

class FakeBackground : BackgroundPort {
  val calls = mutableListOf<String>()
  var failure: RuntimeException? = null
  override fun acquire(kind: String, reason: String): String {
    calls.add("acquire:$kind:$reason")
    failure?.let { throw it }
    return "background-1"
  }

  override fun release(leaseId: String) {
    calls.add("release:$leaseId")
    failure?.let { throw it }
  }

  override fun update(leaseId: String, title: String, body: String?) {
    calls.add("update:$leaseId:$title:$body")
    failure?.let { throw it }
  }
}

/** Runs tasks only when [runAll] is called, so tests can interleave cancellation. */
class QueuedExecutor : Executor {
  private val tasks = ArrayDeque<Runnable>()
  override fun execute(command: Runnable) {
    tasks.addLast(command)
  }

  fun runAll() {
    while (tasks.isNotEmpty()) tasks.removeFirst().run()
  }

  fun size() = tasks.size
}

val DirectExecutor = Executor { it.run() }

internal class CapturedSessionReply : RustCoreSessions.Reply {
  val resolved = mutableListOf<String?>()
  val rejected = mutableListOf<RustCoreRejection>()
  override fun resolve(value: String?) {
    resolved.add(value)
  }

  override fun reject(rejection: RustCoreRejection) {
    rejected.add(rejection)
  }

  fun single(): String? {
    assertEquals("rejections: ${rejected.map { it.toJson() }}", 0, rejected.size)
    assertEquals(1, resolved.size)
    return resolved[0]
  }

  fun rejection(): RustCoreRejection {
    assertEquals(0, resolved.size)
    assertEquals(1, rejected.size)
    return rejected[0]
  }
}

internal fun unusedRadioHost(): MobileCoreBridge.RadioHost =
  java.lang.reflect.Proxy.newProxyInstance(
    MobileCoreBridge.RadioHost::class.java.classLoader,
    arrayOf(MobileCoreBridge.RadioHost::class.java)
  ) { _, method, _ -> throw AssertionError("radio host must not be driven here: ${method.name}") } as MobileCoreBridge.RadioHost
