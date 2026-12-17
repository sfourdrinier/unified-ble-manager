# Quest Android BLE probe

This panel app opens an application-native session on UBM's Android runtime.
Use it on Quest 3 or Quest 3S with a known BLE peripheral. The immersive
export exercises a separate app lifecycle.

Build the ARM64 debug APK using the repository wrapper and Android SDK.

```sh
./example/android/gradlew -p examples/quest-android-probe :app:assembleDebug
```

The APK is at `examples/quest-android-probe/app/build/outputs/apk/debug/app-debug.apk`.
Set `UBM_NATIVE_BUILD=source` for the same build command when verifying changes
to native Rust. The runtime's canonical Gradle tasks build and verify the JNI
library. The release package also exercises R8.

```sh
python3 examples/quest-android-probe/verify-apk.py \
  examples/quest-android-probe/app/build/outputs/apk/debug/app-debug.apk
```

The verifier checks the ARM64 JNI payload and alignment, the final manifest,
and native entry points in the packaged DEX. Pass the release APK as another
argument to check the R8 output.

1. Select **Permissions** and grant Nearby devices on the headset. To cover
   denial, run once with denial and use **Adapter state** to observe actual
   authorization. Restore access through the headset's Settings if needed.
2. Select **Open** and confirm that the native build, contract, and adapter
   state appear. Use **Start scan**, optionally with the advertised service
   UUID. Pick a peer while the scan is active or after it ends. The list uses
   the most recent nonempty advertised name observed during that scan.
3. Select **Connect** and **Discover**. Pick a characteristic from the
   discovered database. Test **Read** and **Subscribe** using ordinary
   read/notification support. The stream panel reports received byte previews
   and the native source ordinal when provided. Use a writable fixture for the
   write buttons. On a fixture that echoes, write `0080ff` with a response,
   read it back, and compare the exact displayed bytes.
4. Select **Unsubscribe**, **Disconnect** and **Close**. Start a new session
   and reconnect. To cover cancellation, choose **Cancel operation** while a
   connect or GATT request is outstanding, then inspect its final outcome.

The status log is available with the Android log tag `UbmQuestProbe`. Keep the
app and accessory model/firmware, exact APK hash, native build identity and
observed exits with the test result. The app shows up to 200 distinct scan peers
in one scan and displays the first 64 bytes of each value.
