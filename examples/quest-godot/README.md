# Godot Quest BLE qualification scene

Use Godot 4.8-stable with the matching Android export templates, JDK 17,
Python 3, and the SDK versions listed in Godot's Android export guide.
Install the Gradle Android build template for this project. The export preset
targets Quest 3 and Quest 3S, builds only ARM64, and uses the Quest OpenXR
vendor plug-in.

From the repository root, stage the OpenXR vendor add-on and the prebuilt
Rust GDExtension for the profile you intend to export:

```sh
sh examples/quest-godot/install-openxr-vendors.sh
sh bindings/godot/android/stage-addon.sh release \
    bindings/godot/target/aarch64-linux-android/release/libubm_godot.so \
    examples/quest-godot/addons/ubm_quest
```

With a test signing key configured for the **Meta Quest** preset, export
from Godot or use the same preset from the CLI:

```sh
godot --headless --path examples/quest-godot --install-android-build-template \
    --export-release "Meta Quest" "$PWD/examples/quest-godot/ubm-quest.apk"
```

Set `UBM_NATIVE_BUILD=source` for `stage-addon.sh` when validating a Rust
change. Use the existing repository-pinned Rust/NDK setup and the same
profile for the runtime and GDExtension. For a debug export, build and
stage both debug artifacts. The staging script verifies that the supplied
library is ARM64, 16 KiB aligned, and exports the expected entry points.
It uses the SDK's NDK `llvm-readelf` or a `readelf` on `PATH` and copies the
two AARs and their SHA-256 checksums to the project's add-on folder.

The library add-on leaves manifest permissions to the containing
application. This scene declares `BLUETOOTH_SCAN` with
`neverForLocation` and `BLUETOOTH_CONNECT` via its own export plug-in.
Copy only `addons/ubm_quest` to another Godot project. Enable it in
**Project Settings → Plugins**, add the permissions appropriate to that
application, and pass any relevant optional Android integration settings
through its own manifest.

On the heart monitor screen, press **A** on the right controller to run
the highlighted action.

1. Press **A** to find sensors. If prompted, allow Nearby devices. The
   scan continues after you grant access.
2. The selected sensor appears by name. If several are found, press **B**
   for the next one. Press **A** to start monitoring.
3. Press **A** to stop and freeze the graph. Press **A** again to restart,
   or **B** to disconnect and find another sensor.

The chart shows the last 30 seconds of received heart rate (bpm) and RR
intervals (ms). The H10 measures RR intervals from ECG. Optical Polar
devices report a different signal called PPI.
[Polar PPI documentation](https://github.com/polarofficial/polar-ble-sdk/blob/master/documentation/PPIData.md).
The standard Heart Rate Measurement does not contain a measurement
timestamp. The chart uses the app's monotonic receipt time and spaces
multiple RR samples in one packet by their reported intervals.

Click the right thumbstick to open BLE diagnostics. In diagnostics,
**A/B** choose an action and clicking the stick runs it. Choose **Back
to heart monitor** to return. For the generic BLE test, use **Open BLE
session** and **Start scan**.
The panel keeps the latest nonempty advertised name received during the
scan. Select the fixture, connect, and discover its characteristics.
Exercise read and notifications, then unsubscribe, disconnect, and close.
While a request is pending, select **Cancel pending operation** to request
cancellation and observe the original operation's result.
To test writes, select characteristic `c00d0002-9870-40b5-991a-55afe3cc0001`
on the fixture, then run **Write fixture bytes**. The action sends `00 80 ff`
only when the selected characteristic matches the configured fixture UUID.
For a different fixture, set `--fixture-write-uuid=<uuid>` after the `--`
user-argument separator in the export preset's extra command-line arguments.

Run the scene's desktop regression tests with Godot 4.8:

```sh
godot --headless --path examples/quest-godot --xr-mode off --script res://tests/ble_harness_test.gd
```

Inspect the exported release with Python 3, the Android SDK command-line
tools, and an ELF reader such as the NDK's `llvm-readelf`. Set `ANDROID_HOME`
for NDK discovery if `llvm-readelf` or `readelf` is outside `PATH`.

```sh
python3 examples/quest-godot/verify-apk.py examples/quest-godot/ubm-quest.apk \
    "$ANDROID_HOME/cmdline-tools/latest/bin/apkanalyzer"
"$ANDROID_HOME/build-tools/36.1.0/zipalign" -c -P 16 -v 4 \
    examples/quest-godot/ubm-quest.apk
```
