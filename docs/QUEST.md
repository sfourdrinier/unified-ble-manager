# Android Rust and Godot on Meta Quest

The standalone Android runtime and the React Native adapter share one
Android GATT implementation and one Rust process owner. The native runtime
supports an ARM64 process and the qualification projects target Quest 3 and
Quest 3S. The runtime's default manifest leaves permissions and optional
background-service declarations to the consuming application.

## Build the Godot add-on

Run the staging commands in a repository checkout. Use Godot 4.8-stable,
its matching export templates, and the repository Rust and Android NDK
toolchain. The example export preset sets Android minimum API 32 and target
API 34. Build the extension with the API 32 linker and 16 KiB ELF alignment.

```sh
ubm_ndk_bin="$ANDROID_HOME/ndk/27.1.12297006/toolchains/llvm/prebuilt/darwin-x86_64/bin"
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$ubm_ndk_bin/aarch64-linux-android32-clang" \
CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384" \
cargo build --locked --manifest-path bindings/godot/Cargo.toml --target aarch64-linux-android --release

sh bindings/godot/android/stage-addon.sh release \
  bindings/godot/target/aarch64-linux-android/release/libubm_godot.so \
  examples/quest-godot/addons/ubm_quest
```

The linker path above is for macOS. On Linux use the NDK's `linux-x86_64`
directory. The staging script builds the Android runtime and Godot plugin
AARs together. Select `UBM_NATIVE_BUILD=source` when the runtime has native
source changes. The runtime's existing builder verifies the JNI binary.
The staged add-on uses Gradle export. See the
[immersive test project](../examples/quest-godot/README.md) for export and
on-headset test steps.

Enable the add-on, declare the application's Bluetooth permissions, and
use the `UbmAndroidHost` singleton to request Nearby devices from a user
interaction. A scene owns an `UbmBle` node. `open()` requests session
admission and `poll()` reports its outcome. `request_cancellable()`
returns a local reply handle. `cancel(handle)` requests cancellation
and the original reply reports what happened. `request_bytes()` accepts a
`PackedByteArray` for a write. Reads and notifications return their bytes
as `PackedByteArray`. Advertisement rows carry radio bytes in the
`advertisement` dictionary alongside their JSON metadata. Call `poll()`
during processing to collect ready data in bridge delivery order.
`close()` requests release and the `closed` result confirms cleanup.
A release refusal preserves the same session for retry. Native release starts
even if the scene stops polling after requesting close.

## Use the runtime from another Android app

Include the package's `android/` Gradle project as `:ubm-android-runtime`.
Consume the generated Gradle project or its staged AAR. A flat-file AAR
consumer also resolves AndroidX Core and Kotlin stdlib, as the Godot
export plugin does. Construct `ubm_android::AndroidHost` from an Android
application context and the application class loader. Its Rust client
provides asynchronous admission, ordered polling and close. It uses the
existing [mobile operation vocabulary](MOBILE_RUST_WIRE.md) for commands.
The app can register `AndroidCompanionHost` from the current Activity and
forward activity results for the platform companion chooser.

Build the [standalone Quest probe](../examples/quest-android-probe/README.md)
for a compact APK using the native application session directly. Its APK
verifier checks API levels, the merged manifest, the single ARM64 Rust
runtime, retained JNI methods and 16 KiB alignment.

## Runtime and qualification

The client processes the existing private mobile transport on worker
threads. A native wake schedules the first drain immediately. Godot polls
up to 16 ready records and 64 KiB of projected data per call, with one
oversized first record allowed to make progress. JNI, GATT calls and the
projection of JSON metadata run outside the frame loop. The private mobile
wire still encodes bytes between the native runtime and the Rust client.
The Godot adapter exposes ordinary GATT and ordered session operations.
The advanced native consumer reservation API requires an application-owned
JNI session with explicit retirement of its retained consumers.

The [Quest 3 smoke test](evidence/quest-3-smoke-2026-12-17.md) exercised
the panel probe and the immersive scene with a real Heart Rate sensor and a
GATT echo fixture. The [qualification matrix](platforms/QUEST_RUST_IMPLEMENTATION_PLAN.md#qualification-matrix)
covers the remaining Horizon OS builds, capability refusals, restart,
concurrent streams and performance.
