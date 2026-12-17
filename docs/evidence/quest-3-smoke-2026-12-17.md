# Quest 3 physical BLE smoke test, 2026-12-17

One Quest 3 ran Android 14 (API 34), build `UP1A.231005.007.A1`,
incremental build `53145330037100520`. The Godot release APK initialized
OpenXR 1.1.63 on the Oculus 210.184.0 runtime. The local code was based on
`79ba7a9ba11bd2e5370df474d53ff1f60f8c857c` with the Quest changes in the
working tree.

The standalone panel opened a native Android session, reported authorized
and powered-on Bluetooth, admitted an unfiltered scan, delivered
advertisements and the scan timeout, then closed and reopened a session.
The panel APK used for those steps had SHA-256
`fb29898cacdab8800d7e08ee219a799d94b32de68b638311c06ecbc5426070f2`.

The automated immersive run used the same ARM64 production libraries as the
Godot release export. The test script selected actions and logged outcomes.
Its APK had SHA-256
`4699994166c2813894c5d856c0c315346cf9024d0a8f9effeb9e2aa10b8ad784`.

| Scenario | Observed result |
| --- | --- |
| Permissions and startup | The immersive app started with Nearby devices access denied, displayed the permission request, and opened a Rust session after the headset user granted access. |
| Polar H10 | A Heart Rate service scan matched the strap by its advertised name. The app stopped the scan, connected, discovered the Heart Rate Measurement characteristic, and subscribed. It received six four-byte notifications with zero reported drops, then unsubscribed and disconnected. |
| CoreBluetooth echo fixture on macOS 26.6.2 | A scan for the fixture service found it. The app connected, discovered GATT, read `00 80 ff`, and subscribed. All 40 writes with response produced byte-exact notifications. Four readbacks matched and the app reported zero drops. It unsubscribed, disconnected, reconnected, and discovered GATT again. |
| Teardown | Closing while connected completed. A new session opened and closed. |

The echo loop took 4.42 seconds across 318 frames. The p99 time spent
polling and handling BLE messages was 54 µs over 217 idle frames and 131 µs
over the echo loop. The test ran at approximately 72 Hz. These timings
cover Godot's frame-side work and are separate from the physical callback
latency, sustained two-peer workload, and 90 Hz performance gates.

The ARM64 `libubm_godot.so` SHA-256 was
`aab52abb08eb9b468c78b225e37fc2ff3a7da0823c5f4d4f2a8e56470a937857`.
The ARM64 `libubm5_jni_echo.so` SHA-256 was
`a16382f8ecdf5892c58e789fbc7c47cf1253c299d2f79318429f2e0c0aad9f49`.
The JNI runtime reported mobile contract `C-UBM.0.1.2-DRAFT` and source
digest `3ff371b707f52157de36594703482da88cec17f19c31dda3d9252f970050e503`.

After the scan picker was updated to retain observed names, the signed Godot
APK with SHA-256
`be26dfccce0ee82cd23a49c061b81e9da70f73c9a91350c93a2c5065a45f1202`
was installed and initialized OpenXR on the same headset. Its native
libraries matched the automated test binary.

The remaining [qualification matrix](../platforms/QUEST_RUST_IMPLEMENTATION_PLAN.md#qualification-matrix)
includes Quest 3S, suspend and recovery, sustained load, and the other
platform-specific capabilities.

## Heart monitor follow-up

On the same Quest 3 and Polar H10, an instrumented copy of the Godot scene
ran the **Find heart sensors** and **Start heart monitor** actions, received
at least five heart-rate and RR samples, and rendered the chart viewport
with OpenXR initialized. **Stop heart monitor** confirmed unsubscribe and
froze the history. Restart filled a fresh chart, and the second stop and
session close both settled. The test logged outcomes and counts without
retaining the measured values.

The instrumented APK SHA-256 was
`e8bfcf644966d4b91ed3b185278b97657b67ab900a44f5e8c012581383a62105`.
The interactive heart-monitor APK SHA-256 was
`1a92f78148b030dbb5978446b359b96038080103019fc6cdb4bedc0c04566627`.

## Guided controls follow-up

On the same Quest 3, an automated smoke test invoked the controller actions
on the redesigned screen. **A** found the Polar H10, started the stream,
stopped it, and restarted it. The test sampled the rendered viewport and
confirmed both chart traces were drawn. The graph stayed frozen after
stopping. **B** disconnected and discovered the strap again. The right
thumbstick opened diagnostics and returned to the monitor. Native session
close completed afterward. The test instrumented controller dispatch
without pressing the hardware buttons.

The test APK SHA-256 was
`08bb438eb84cf5b4a704912ea278a61ea483037d4edf25ceae2b912bb9a3756a`.
The signed interactive APK SHA-256 was
`5103e976a1d0152d61a1ef2786d6d7771fde23330f7a4e148267fa47a8916ad3`.
After installation, the headset displayed the live H10 chart and the
highlighted **A Stop** action in the interactive build.
