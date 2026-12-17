// __tests__/AndroidModernization.js

const fs = require('fs')
const path = require('path')

const root = path.join(__dirname, '..')

function read(relativePath) {
  return fs.readFileSync(path.join(root, relativePath), 'utf8')
}

describe('Android RN 0.86 unified protocol boundary', () => {
  test('keeps RustCore scan recovery bytes on a dedicated lifecycle-fenced JSI runtime', () => {
    const module = read(
      'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/rustcore/UnifiedBleRustCoreModule.java'
    )
    const binding = read('android/src/main/jni/UnifiedBleProtocolJsiBinding.cpp')

    expect(module).toContain('installScanFailureRecoveryBinaryRuntime')
    expect(module).toContain('uninstallScanFailureRecoveryBinaryRuntime')
    expect(module).toContain('copySelectedScanFailureRecoveryPage')
    expect(module).toContain('selectionGeneration')
    expect(module).toContain('binding')
    expect(binding).toContain('__unifiedBleRustCoreScanFailureRecoveryV1')
    expect(binding).toContain('RustCoreScanFailureRecoveryBinaryRuntime')
    expect(binding).toContain('NativeScanRecoveryJsiBinding')
    expect(binding).toContain('jsi::Uint8Array output')
    expect(binding).toContain('selectionGeneration')
    expect(binding).toContain('state->binding')
    // An asynchronous install may run after replacement. It must only publish
    // the state currently registered for this owner, not merely any state.
    expect(binding).toContain('current->second == state')
    expect(binding).toContain('nextOffset')
    expect(binding).toContain('"done"')
    expect(binding).not.toContain('nativeScanFailureRecoveryReadBytesForBinding')
  })

  test('uses Android API 36 defaults and the modern React Android artifact', () => {
    const gradleProperties = read('android/gradle.properties')
    const buildGradle = read('android/build.gradle')

    expect(gradleProperties).toContain('BlePlx_compileSdkVersion=36')
    expect(gradleProperties).toContain('BlePlx_targetSdkVersion=36')
    expect(buildGradle).toContain('implementation "com.facebook.react:react-android"')
    expect(buildGradle).toContain('apply plugin: "com.facebook.react"')
    expect(buildGradle).toContain('codegenJavaPackageName = "com.sfourdrinier.unifiedblemanager"')
    expect(buildGradle).not.toContain('com.facebook.react:react-native:+')
    expect(buildGradle).not.toContain('TurboReactPackage')
  })

  test('uses the current Android Gradle DSL without changing configured SDK semantics', () => {
    const buildGradle = read('android/build.gradle')

    expect(buildGradle).toContain('compileSdk = getExtOrIntegerDefault("compileSdkVersion")')
    expect(buildGradle).toContain('minSdk = getExtOrIntegerDefault("minSdkVersion")')
    expect(buildGradle).toContain('targetSdk = getExtOrIntegerDefault("targetSdkVersion")')
    expect(buildGradle).toContain('lint {')
    expect(buildGradle).toContain('prefab = !standalone')
    expect(buildGradle).not.toContain('compileSdkVersion getExtOrIntegerDefault')
    expect(buildGradle).not.toContain('minSdkVersion getExtOrIntegerDefault')
    expect(buildGradle).not.toContain('targetSdkVersion getExtOrIntegerDefault')
    expect(buildGradle).not.toContain('lintOptions {')
    expect(buildGradle).not.toContain('prefab true')
  })

  test('registers only the generated protocol, Expo runtime, and Rust core TurboModules', () => {
    const packageJava = read('android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/BlePlxPackage.java')
    const controlJava = read(
      'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/protocol/UnifiedBleProtocolControlModule.java'
    )
    const rustCoreModule = read(
      'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/rustcore/UnifiedBleRustCoreModule.java'
    )
    const codegenConfig = JSON.parse(read('package.json')).codegenConfig

    expect(packageJava).toContain('import com.facebook.react.BaseReactPackage;')
    expect(packageJava).toContain('import com.sfourdrinier.unifiedblemanager.protocol.UnifiedBleProtocolControlModule;')
    expect(packageJava).toContain('if (UnifiedBleProtocolControlModule.NAME.equals(name))')
    expect(packageJava).toContain('UnifiedBleProtocolControlModule.class.getName()')
    expect(packageJava).toContain('UnifiedBleExpoRuntimeModule.NAME')
    expect(packageJava).toContain('UnifiedBleExpoRuntimeModule.class.getName()')
    // R01 contract update (justified): `UnifiedBleRustCoreModule` is the
    // D3(a) production session facade over the JNI cdylib (router +
    // JVM-tested op table), registered alongside the protocol modules.
    // Third TurboModule by design, not legacy residue.
    expect(packageJava).toContain('import com.sfourdrinier.unifiedblemanager.rustcore.UnifiedBleRustCoreModule;')
    expect(packageJava).toContain('if (UnifiedBleRustCoreModule.NAME.equals(name))')
    expect(packageJava).toContain('UnifiedBleRustCoreModule.class.getName()')
    expect(rustCoreModule).toContain('import com.ubm.core.MobileCoreBridge;')
    expect(packageJava).not.toMatch(/\bBlePlxModule\b|\bNativeBlePlxSpec\b/)
    expect(packageJava.match(/moduleInfos\.put\(/g)).toHaveLength(3)
    expect(controlJava).toContain('extends NativeUnifiedBleProtocolControlSpec')
    expect(controlJava).toContain('public static final String NAME = "UnifiedBleProtocolControl"')
    expect(controlJava).toContain('UnifiedBleProtocolJsiBinding.install')
    expect(controlJava).not.toContain('Base64')
    expect(codegenConfig.jsSrcsDir).toBe('src')
  })

  test('keeps foreground-service declarations explicit to the Expo plugin', () => {
    const manifests = [
      read('android/src/main/AndroidManifest.xml'),
      read('android/src/main/AndroidManifestNew.xml'),
      read('example/android/app/src/main/AndroidManifest.xml')
    ]
    const plugin = read('plugin/src/withBLE.ts')

    for (const manifest of manifests) {
      // Companion background-start permission is not an FGS declaration.
      // The consumer still opts into the actual foreground-service permissions.
      expect(manifest).not.toMatch(
        /BlePlxForegroundService|android\.permission\.FOREGROUND_SERVICE(?:_CONNECTED_DEVICE)?["']|android\.permission\.POST_NOTIFICATIONS["']/
      )
    }
    expect(plugin).toContain('withBLEAndroidForegroundService')
    expect(fs.existsSync(path.join(root, 'plugin/src/withBLEAndroidForegroundService.ts'))).toBe(true)
  })

  test('keeps legacy location policy in host-owned manifests, not the active AAR manifest', () => {
    const activeLibraryManifest = read('android/src/main/AndroidManifestNew.xml')
    const legacyLibraryManifest = read('android/src/main/AndroidManifest.xml')
    const classicRnHostManifest = read('example/android/app/src/main/AndroidManifest.xml')
    const buildGradle = read('android/build.gradle')

    expect(buildGradle).toContain('manifest.srcFile "src/main/AndroidManifestNew.xml"')
    expect(activeLibraryManifest).not.toMatch(/ACCESS_(?:COARSE|FINE)_LOCATION/)
    expect(activeLibraryManifest).toContain('android.permission.BLUETOOTH_SCAN')
    expect(activeLibraryManifest).toContain('android.permission.BLUETOOTH_CONNECT')

    expect(legacyLibraryManifest).toContain('android.permission.ACCESS_COARSE_LOCATION')
    expect(legacyLibraryManifest).toContain('android.permission.ACCESS_FINE_LOCATION')
    expect(classicRnHostManifest).toContain('android.permission.ACCESS_FINE_LOCATION')
    expect(classicRnHostManifest).toContain('android:maxSdkVersion="30"')
  })

  test('implements the configured foreground service as an explicit ref-counted native lease', () => {
    const control = read(
      'android/src/reactHost/java/com/sfourdrinier/unifiedblemanager/protocol/UnifiedBleProtocolControlModule.java'
    )
    const driver = read(
      'android/src/main/java/com/sfourdrinier/unifiedblemanager/background/AndroidConnectedDeviceForegroundServiceDriver.java'
    )
    const registry = read(
      'android/src/main/java/com/sfourdrinier/unifiedblemanager/background/ConnectedDeviceForegroundServiceLeaseRegistry.java'
    )
    const service = read('android/src/main/java/com/sfourdrinier/unifiedblemanager/BlePlxForegroundService.java')

    expect(control).toContain('backgroundLeases.acquire(reason)')
    expect(control).toContain('backgroundLeases.release(leaseId)')
    expect(driver).toContain('startForegroundService')
    expect(driver).toContain('stopService')
    expect(registry).toContain('driver.start(reason, selected)')
    expect(registry).toContain('foregroundServiceConfigurationConflict')
    expect(registry).toContain('retryPendingStartCleanup()')
    expect(registry).toContain('last = leases.size() == 1')
    expect(registry).toContain('if (last) driver.stop()')
    expect(service).toContain('startForeground')
    expect(service).toContain('START_NOT_STICKY')
    expect(service).toContain('FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE')
    expect(`${control}\n${driver}\n${registry}\n${service}`).not.toMatch(/\.startScan\(|\.reconnect\(/)
  })
})
