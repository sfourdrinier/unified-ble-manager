// __tests__/OwnedCore.structure.test.js

const fs = require('fs')
const path = require('path')

const root = path.join(__dirname, '..')
const androidRoot = path.join(root, 'android/src/main/java/com/sfourdrinier/unifiedblemanager')

function javaAndKotlinFiles(directory) {
  return fs
    .readdirSync(directory, { withFileTypes: true })
    .flatMap(entry => {
      const entryPath = path.join(directory, entry.name)
      if (entry.isDirectory()) return javaAndKotlinFiles(entryPath)
      return entry.isFile() && /\.(?:java|kt)$/.test(entry.name)
        ? [path.relative(androidRoot, entryPath).split(path.sep).join('/')]
        : []
    })
    .sort()
}

describe('Unified Android native protocol structure', () => {
  test('keeps the protocol radio and generated control module as the only Android runtime boundary', () => {
    const dispatcher = fs.readFileSync(
      path.join(
        root,
        'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/protocol/UnifiedBleProtocolAndroidDispatcher.kt'
      ),
      'utf8'
    )
    const radio = fs.readFileSync(
      path.join(root, 'android/src/main/java/com/sfourdrinier/unifiedblemanager/radio/OwnedAndroidGattRadio.kt'),
      'utf8'
    )
    const buildGradle = fs.readFileSync(path.join(root, 'android/build.gradle'), 'utf8')
    const reactHost = path.join(root, 'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager')
    expect(javaAndKotlinFiles(reactHost).map(file => path.basename(file)).sort()).toEqual([
      'BlePlxPackage.java',
      'HostHeadlessContinuation.kt',
      'ReactCompanionChooser.kt',
      'UbmHeadlessContinuationService.kt',
      'UnifiedBleExpoRuntimeModule.java',
      'UnifiedBleProtocolAndroidDispatcher.kt',
      'UnifiedBleProtocolControlModule.java',
      'UnifiedBleProtocolJsiBinding.java',
      'UnifiedBleRustCoreModule.java'
    ])

    expect(javaAndKotlinFiles(androidRoot)).toEqual([
      // Shared typed metadata access keeps manifest values safe at every
      // Android bundle boundary; it is part of the current source graph.
      'AndroidBundleMetadata.java',
      'BlePlxForegroundService.java',
      'background/AndroidConnectedDeviceForegroundServiceDriver.java',
      'background/BlePlxForegroundServiceRecoveryReceiver.java',
      'background/ConnectedDeviceForegroundServiceDriver.java',
      'background/ConnectedDeviceForegroundServiceLeaseRegistry.java',
      'background/ForegroundServiceControlException.java',
      'background/ForegroundServiceNotificationConfiguration.java',
      // FXM contract update (justified): `CompanionAssociations` is the
      // pure Companion Device Manager association lookup both associate
      // routes share (finding 236: report the existing association for a
      // named device instead of accumulating a duplicate). Covered by
      // `CompanionAssociationsTest`. Boundary member by design.
      'companion/CompanionAssociations.java',
      // Issue #212 contract update (justified): the `presence` package is
      // the Companion Device Manager presence endpoint (API 31+) that wakes
      // the process for armed associated peers — observer, wake
      // coordinator, persisted store, and the bound service. Covered by
      // `CompanionPresenceObserverTest` and `PresenceWakeCoordinatorTest`.
      // Boundary member by design, not legacy residue.
      // Background continuation (contract update, justified): the standing
      // order an application declares while it is alive, the store that keeps
      // it across process death, and transport-only mapping to the shared Rust
      // executor — reconnect and resubscribe with no JavaScript. Covered by
      // shared native policy tests, Kotlin mapping tests and the real JNI
      // continuation roundtrip. Boundary members by design: the wake
      // has no other way to act on what the application declared.
      'presence/BackgroundContinuation.kt',
      'presence/BackgroundContinuationStore.kt',
      'presence/CompanionPresenceObserver.kt',
      'presence/ContinuationHandoff.kt',
      // Bounded cold headless admission, typed wake outcomes, and shared FGS
      // ownership are exercised by the Android continuation JVM suites.
      'presence/HeadlessDispatchAdmission.kt',
      'presence/NativeContinuationBinding.kt',
      'presence/PresenceContinuationExecution.kt',
      'presence/PresenceForegroundContinuation.kt',
      'presence/PresenceRestoredStore.kt',
      'presence/PresenceWakeCoordinator.kt',
      'presence/UbmCompanionPresenceService.kt',
      // R02 contract update (justified): `CoreCommandAuthority` is the
      // admission table the dispatcher consults before radio execution
      // (covered commands + scoped exceptions + core*-coded terminals),
      // covered by `CoreCommandAuthorityTest`. Boundary member by design.
      'protocol/CoreCommandAuthority.kt',
      // FXH contract update (justified): `LegacyCompanionAssociationRequests`
      // is the pure Companion Device Manager request builder the legacy
      // protocol-control association shares with the Rust-route chooser's LE
      // treatment (finding 222 twin: BLE-only filter, single-device only for
      // named requests). Dependency-free holder so JVM unit tests can pin it
      // without loading the native library; covered by
      // `UnifiedBleProtocolControlModuleAssociationTest`. Boundary member by
      // design, not boundary growth by accident.
      'protocol/LegacyCompanionAssociationRequests.java',
      'protocol/ProtocolCommandDecoder.kt',
      'protocol/ProtocolWireEncoder.kt',
      'protocol/generated/NativeProtocolV2Schema.kt',
      // Runtime-gated public Android encryption/subrate API adapters.
      'radio/AndroidEncryptionApi.kt',
      'radio/AndroidGattDisconnectOwners.kt',
      // Ordered notification groups are an admitted native boundary: they
      // preserve the radio callback order through the Rust session rather
      // than reconstructing it in JavaScript.
      'radio/AndroidOrderedGroupOwner.kt',
      'radio/AndroidOrderedOpenSlots.kt',
      'radio/AndroidSubrateApi.kt',
      'radio/DeferredCoreShadow.kt',
      'radio/GattCentralWire.kt',
      'radio/GattOccurrenceResolver.kt',
      'radio/NotificationOwnershipFifo.kt',
      'radio/OrderedMarkerTransactions.kt',
      'radio/OrderedNotificationSource.kt',
      'radio/OwnedAndroidGattRadio.kt',
      'radio/OwnedAndroidLog.kt',
      'radio/UbmGattCentralBridge.kt',
      // F01 contract update (justified): `UbmGattCoreBinding` is the
      // production call site that instantiates the bridge with real JNI
      // (the gap F01 flagged) — a thin fail-closed Android adapter in the
      // same `radio` package, covered by `UbmGattCoreBindingTest`. It is a
      // boundary member by design, not boundary growth by accident.
      'radio/UbmGattCoreBinding.kt',
      // R01 contract update (justified): the `rustcore` package is the
      // D3(a) production session facade (module shell + JVM-tested op
      // router over the JNI cdylib), covered by
      // `RustCoreSessionRouterTest`. Boundary member by design.
      // R01 Phase 3 contract update (justified): `RustCoreAdapterStateReader`
      // is the production platform read behind `adapter.state` (live
      // BluetoothAdapter state, owned-radio mapping); the router stays
      // dependency-free behind the injected reader seam. Boundary member
      // by design.
      // PR210-01/14/17 contract update (justified): the process-owned Rust
      // mobile host on Android. The module shell (UnifiedBleRustCoreModule)
      // delegates to JVM-tested RustCoreSessions; RustCoreProcessHost installs
      // the one host; RustRadioHostAdapter serves MobileCoreBridge.RadioHost
      // over OwnedRadioPort -> OwnedAndroidGattRadio. Covered by
      // RustRadioHostAdapterTest, RustCoreSessionsTest, RustCoreJsonTest and
      // OwnedRadioPortMappingTest. RustCoreAdapterStateReader and
      // RustCoreSessionRouter are legacy, kept until Phase 4 deletion.
      'rustcore/AndroidCompanionChooser.kt',
      'rustcore/AndroidCompanionHost.kt',
      'rustcore/AndroidOwnerQuiescenceCoordinator.kt',
      'rustcore/AndroidRadioPort.kt',
      'rustcore/MobileCorePort.kt',
      // Application sessions reuse RustCoreProcessHost across RN module replacement.
      'rustcore/NativeSessionOwner.kt',
      'rustcore/OrderedGroupBridgeMapper.kt',
      'rustcore/OrderedGroupPort.kt',
      'rustcore/OwnedOrderedGroupPort.kt',
      'rustcore/OwnedRadioPort.kt',
      'rustcore/PlatformServicePorts.kt',
      'rustcore/RustCoreAdapterStateReader.java',
      'rustcore/RustCoreJson.kt',
      'rustcore/RustCorePlatformValues.kt',
      'rustcore/RustCoreProcessHost.kt',
      'rustcore/RustCoreRejection.kt',
      'rustcore/RustCoreSessionRouter.java',
      'rustcore/RustCoreSessions.kt',
      'rustcore/RustRadioHostAdapter.kt'
    ])
    expect(dispatcher).toContain('OwnedAndroidGattRadio')
    expect(dispatcher).not.toMatch(/com\.sfourdrinier\.unifiedblemanager\.(adapter|converter)|Base64|BlePlxModule/)
    expect(radio).toContain('fun readCharacteristicExact')
    expect(radio).toContain('fun writeCharacteristicExact')
    expect(radio).toContain('fun setNotifyExact')
    expect(radio).not.toMatch(/com\.sfourdrinier\.unifiedblemanager\.(adapter|converter)|Base64/)
    expect(buildGradle).not.toMatch(/rxandroidble|rxjava/i)
  })
})
