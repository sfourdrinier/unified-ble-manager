# Mobile Rust owner and wire `ubm-mobile-wire/3`

This document describes how React Native (Android and iOS) reaches the Rust
core. It is the frozen interface between four parts:

- the Rust owner: `crates/ubm-mobile`;
- the native facades: JNI `com.ubm.core.MobileCoreBridge` and the UniFFI
  `Mobile*` types in `bindings/uniffi/src/ubm_echo.udl`;
- the platform radio adapters: Kotlin over `OwnedAndroidGattRadio`, and Swift
  over `OwnedCoreBluetoothProtocolRadio`;
- the TypeScript codec: `src/backends/reactnative/rust-core-wire.ts`.

The schema exists in two places only, Rust and TS. Golden vectors bind the two
(see [Golden vectors](#golden-vectors)). Java and Swift never parse
JavaScript radio arguments. OS accessory setup is a separate, versioned
host-control seam: `chooseAccessory` / `cancelAccessoryChoice` and
`accessoryChooserAvailable` on the TurboModule. The Apple seam uses strict
`ubm-accessory-chooser/1` JSON and AccessorySetupKit, not a second radio or Rust
session. The native facade verifies app allowlists before picker allocation.
Service UUID matching accepts equivalent short and full BLE UUIDs, but builds
the ASK descriptor from the first matching `NSAccessorySetupBluetoothServices`
declaration. This preserves the declared representation required by ASK;
an undeclared service is refused before session or picker allocation.
In an ASK-declared app, an ordinary launch and adapter-state observation do not
create a global-permission CoreBluetooth central before first accessory setup.
Configured native continuation binds its host first, then checks the OS's actual
authorized-accessory list through a bounded, single-flight native ASK session.
An existing authorized Bluetooth accessory permits native startup without JavaScript; an
empty list leaves central creation to accessory setup or an explicit radio use.
The successful native ASK session remains process-owned. A genuine OS Bluetooth
restoration launch naming the exact configured central identifier retains eager
restoration, as do apps without ASK declarations. Existing centrals and active
radio work are never discarded to make a picker appear. An explicit Bluetooth
permission request or radio operation before ASK may create a global central;
ASK's resulting refusal retains the platform's actual domain, code and reason.
Authorization-query failures are logged as structured native failures and remain
observable as structured `continuationStatus.startupFailure` until an
authoritative successful retry. It retains the native domain/code without
replacing declaration, last-wake or recovery data, or blocking an independent
backlog claim. Missing/null on Android and older hosts means no reported startup
failure; malformed diagnostic records fail closed. Startup is not an OS wake or
completed recovery.
The read-only `authorizedAccessories` TurboModule method returns the versioned
`ubm-accessory-authorized/1` envelope from that same process-owned ASK session:
current OS-authorized Bluetooth UUIDs and ASK display labels only. It does not
open a picker, scan, or create a central. On iOS, `peers.authorized()` maps
those UUIDs to origin-scoped references with unknown connection/reachability;
`peers.resolve()` consults the current list only after the Rust owner returns
no record. This is not physical connection or wake evidence. Non-iOS hosts,
undeclared apps, and older native bindings explicitly report unsupported for
`authorized()`; their ordinary unresolved origin references retain the Rust
directory's `null` result without an ASK fallback.
An explicit scan or connection in an ASK-configured app may allocate the same
process CoreBluetooth central and wait for actual `poweredOn` within the
original Rust operation budget; adapter state, watch, chooser, and this
directory query do not allocate it. Global authorization remains untouched.
An explicit Apple permission request retains its bounded native waiter across
CoreBluetooth delegate updates that still report `notDetermined`. Such an
update is not a refusal or grant; only a decided authorization, the original
deadline, or teardown settles the request.
The ordinary Android public chooser reuses `companion.associate` with its
additive `filtersJson` selector field; Rust validates and canonicalizes that
field before the JNI/UniFFI platform request. Omitted `filtersJson` preserves
the existing exact-name association API. Budgets and cancellation remain owned
by the existing Rust operation tracker. See [`BACKGROUND.md`](BACKGROUND.md).

Discovery service records carry `primary: boolean | null` and
`includedServices: [{uuid, occurrence}] | null`. `null` means unobserved; an
empty array means an observed empty inclusion list. Inclusion references name
service occurrences in the same generation, including repeated UUIDs. An
unresolved target rejects the graph. Android carries actual service type and
included-service identities. Apple waits for included-service callbacks and
retains their original failures before publishing the complete graph.

JNI discovery pre-order level 3 carries an inclusion target's UUID and
occurrence. Service-row property bits 0..1 encode unknown/primary/secondary
as 0/1/2; bit 2 records observed inclusion-list presence. Descriptor and
inclusion-row properties are zero. Characteristic property bits retain their
existing Android meanings. UniFFI uses nullable primary and inclusion fields.
These private native changes require matching generated bindings and UBM
build identity; consumers do not mix old and new artifacts.

## Ownership (one owner per process)

```
JS manager ─┐                          ┌─ PlatformRadio (Kotlin / Swift adapter)
JS manager ─┼─ MobileSession (lease) ─ MobileHost ─ DesktopCentral<ForeignRadio>
JS manager ─┘                          └─ WakeSink (JS wakeup)
```

## Selected scan-failure recovery (expert React Native API)

`react-native` exports `createReactNativeScanFailureRecovery` for a native
application bootstrap that has already selected one app-private scan-failure
recording. This is an expert recovery API; it is not part of `BleManager`, does
not scan, connect, pair, or accept a recording ID or filesystem path from
JavaScript. `open()` creates a native lease and the remaining lifecycle uses
opaque lease, owner, head, and cleanup-receipt handles only. Handles are scoped
to the selected recording and exact native binding. Replacing selection,
retiring a binding, invalidating the TurboModule, or using a handle from a
different binding rejects rather than reading the replacement recording.
Confirmed scan-failure cleanup remains owned until finalization. An exact
finalization retry after reclamation is authenticated within the same host;
durable recovery after a restart uses the recovered recording authority.

The native-selected page route is deliberately a JSI `Uint8Array` boundary:

```ts
read(headHandle, offset) // => { offset, nextOffset, done, bytes: Uint8Array }
```

It is one native operation: metadata and `bytes` describe the same page. A
page is bounded by the native recovery quota. There is no JSON numeric-array
encoding for binary evidence. The raw durable-source route is owner scoped:
`rawInfo`, `rawMember`, `rawToken`, `rawRetire`, `rawRelease`, and
`rawFinalize`. `rawInfo` reports a debugging identity and member/token counts;
`rawMember` reports recipient and delivery identifiers. These records are for
debugging/replay and may contain the private band's identifier where the
application's recording did.

`rawToken(owner, index, offset, maxBytes)` accepts canonical unsigned decimal
`offset` and `maxBytes`; `maxBytes` is required to be in `1..65536`. It returns
one of the following exact tagged values:

| kind                    | fields                                               |
| ----------------------- | ---------------------------------------------------- |
| `null`                  | none                                                 |
| `bool`                  | `value: boolean`                                     |
| `i64`, `u64`, `f64Bits` | `value: string` (exact decimal)                      |
| `map`, `array`          | `count: string` (exact decimal)                      |
| `text`, `bytes`         | `total: string` (exact decimal), `bytes: Uint8Array` |

For `text` and `bytes`, the returned byte window begins at the requested
offset; its next offset is `offset + bytes.byteLength`, and completion is
derivable from `total`. This is the same canonical shape as Electron and
Tauri. Terminal raw controls do not expose a mutable capability: `rawRetire`
and `rawRelease` return `{ completed: true }`; `rawFinalize` returns an opaque
`cleanupReceiptId`, which the ordinary cleanup lifecycle retires.

The global JSI object is installed only while the native selected-recording
binding is live. If it is not installed, the exported read helpers reject
`capability.unsupported`; they never fall back to a mock, another recording, or
a JSON transport. Android evidence currently consists of CMake compilation for
all package ABIs, JVM/JNI lifecycle fixtures (including stale/forged handles,
bounded raw bytes, and retirement rejection), and TypeScript boundary tests.
That is native synthetic evidence, not physical-radio qualification. Apple
availability is reported by its instantiated native module at runtime and must
likewise be treated according to its retained evidence receipt.

## Retained terminal-evidence recovery (React Native)

Joined scan leases bind their independently reserved scope through the private
`scan.evidence.attach` operation before admission succeeds. Its arguments are
`membership`, `terminalEvidenceScope` and the control `operationId`;
`scan.evidence.detach` has the same shape. Both return an empty object. The scope
contains `managerId`, `operationId`, `incarnation` and the optional lossless
`scopeUtf16leBase64` sidecar. Detachment affects only the joined lease, while a
captured terminal keeps its native evidence ownership.

If native staging or commit fails, the bounded drain reports
`scan-evidence-stage-failure` with `ordinal`, the native membership in
`operationId`, the exact `scope`, a boolean `bindingOnly` and a standard
structured wire `error`. A binding-only failure leaves the physical scan live.
This is
a storage-failure observation, not a committed source-terminal receipt. Native
retains the exact source terminal as debt; existing reconciliation/recovery can
retry it without substituting another lease's scope or dropping its bytes.

Successful joined detachment delivers `scan-evidence-detached` with the committed
`evidence` receipt. The retained canonical payload remains an ordinary
`scan-end` with reason `owner-released`; the drain envelope ends only that lease
and never reports that the shared physical source ended.

`scan.evidence.detach` and `scan.stop` also accept an optional `terminal`
snapshot for a local overflow: `reason: 'overflow'`, `droppedItems`,
`droppedBytes` and `replacedItems`. Counts are nonnegative safe integers.
Advertisement ingress loss additionally carries the separate
`sourceLoss: {scope: 'host-global', source: 'advertisement-ingress', lostRecords}`;
that global count is never copied into a per-stream drop counter. If retaining
the loss notice exhausts the stream's control budget, the snapshot instead
contains `reason: 'source-failed'` and the exact normalized error
`{code: 'stream.quota', domain: 'stream', operation: 'bounded-stream.source-loss-control', retryability: 'never', platform: null}`.
The committed local failure drains as `scan-evidence-local-end`, with `ordinal`,
`operationId`, `reason`, `bindingOnly` and its `evidence` receipt. An attach never
accepts a terminal snapshot. Native validates the complete payload before
changing source membership or touching the radio.

Native retained bytes use the producer's `scan-end` or `stream-end` payload.
The React Native backend explicitly decodes that format when the shared core
hydrates a receipt; it does not rewrite saved bytes or change their digest.
Receipt identity, length, digest and scope remain checked before delivery.
Subscription invalidation uses the live provider's established reason, and
public loss counts retain local queue loss in addition to native source loss.

`createReactNativeContinuationRecordings()` exposes
`terminalEvidenceRecovery` for recovering terminal evidence retained by the
process-owned mobile host after JavaScript or the application process restarts.
It is a recovery controller, not a `BleManager` capability: it does not open a
BLE session, request Bluetooth permission, scan, connect, or select a radio.

The first `list()` asks native to reopen its **already authenticated persisted
owner selection**. JavaScript supplies no manager id, recording id, filesystem
path, peer id, or evidence reference. If the application did not configure a
matching native persisted selection, it was retired, a different owner is
retained, or the installed native module does not implement the complete route,
the call fails with `capability.unsupported`; it never guesses a former manager
or searches another owner's evidence.

When a session ends during subscription terminal publication, native retains
the committed bytes and transfers their source authority to recovery. A failed
transfer remains an explicit retryable cleanup obligation.

```ts
import { createReactNativeContinuationRecordings } from 'unified-ble-manager/react-native'

const recovery = createReactNativeContinuationRecordings().terminalEvidenceRecovery
const page = await recovery.list({ maxItems: 64, maxBytes: 256 * 1024 })

for (const item of page.items) {
  // `handle` is native-lease opaque. `reference` is descriptive evidence
  // identity when committed, never an input authority.
  const chunks: Uint8Array[] = []
  for (let offset = 0; ; ) {
    const chunk = await recovery.read(item.handle, { offset, maxBytes: 64 * 1024 })
    chunks.push(chunk.bytes)
    if (chunk.done) break
    offset = chunk.nextOffset
  }
  // Atomically persist the complete exact byte sequence and its item metadata
  // under the application's own durable receipt/idempotency key here.
  await recovery.acknowledge(item.handle)
}
```

An acknowledgement that reached native but whose bridge reply was lost may be
retried with the same opaque handle. JNI and UniFFI retain the latest **256**
such successful acknowledgements for the current recovery lease only. Opening
a new lease, tearing down its binding, or exceeding that bounded window makes
an older handle an explicit `lifecycle.invalid-state` result; it never becomes
authority for another retained row.

`list({ maxItems, maxBytes })` and
`read(handle, { offset, maxBytes })` both require positive safe-integer bounds:
`maxItems` is at most 2,048 and each byte budget is at most 4 MiB. A read
returns owned `Uint8Array` bytes, its supplied `offset`, computed `nextOffset`,
and `done`; a non-final empty page is rejected as malformed rather than causing
an unbounded retry loop. The list item exposes its opaque `handle`, producer,
observed scope, state, and, for committed evidence, the exact reference, byte
length, SHA-256 digest and format version. Those fields are observations for
durable verification; only the opaque handle authorizes a read or ACK and it is
valid only for the native recovery lease that produced it.

`listWithStatus({ maxItems, maxBytes })` is the additive, contention-aware
variant. It returns every cold record it could select plus `busyProducers`
(`scan` and/or `subscription`) for lanes still owned by a live source or a
different recovery lease. `more` remains the bounded-page continuation flag;
it is independent of `busyProducers`. A caller that receives a busy producer
retries that lane after its owner releases authority, without treating its
absence from `items` as deletion or acknowledgement. The established `list()`
route remains strict and reports contention instead of returning a partial
page.

Reading is non-destructive. `acknowledge(handle)` is the only retirement step
and must happen only after the application has durably consumed the **complete
exact** byte sequence and recorded whatever receipt makes that consumption
idempotent. A failed, lost, or skipped ACK leaves the evidence retained for a
later recovery attempt. Never ACK after merely rendering, decoding, buffering,
or forwarding a partial page. Native validates the handle and selected owner on
every operation; stale, foreign, malformed, or replayed handles fail rather
than releasing another owner's evidence.

An item may be `staged` when the original source process persisted the exact
terminal bytes but did not finish its commit before it stopped. After a full
read and durable application receipt, acknowledging that opaque staged handle
authenticates the selected owner, promotes those same retained bytes to a
committed record, and retires it. If promotion cannot run (for example because
native still has a live producer authority), ACK fails and the staged bytes
remain recoverable; it never discards them.

The scan or subscription stream's own terminal drain invokes a distinct
runtime-reservation release. It frees an unused reservation, but an answer of
`{ released: true, retainedForRecovery: true }` means that staged or committed
bytes remain durable across host restart. That release is never an ACK and
cannot retire those bytes; recovery must still read the exact bytes and
explicitly acknowledge the opaque recovery handle.

This route requires a React Native build containing the matching
`UnifiedBleRustCore` TurboModule and an app-native continuation/recording setup
that created the authenticated persisted selection. It is unavailable in Expo
Go, Web, desktop, and a binary predating the four recovery controls. A recovery
hint is only a prompt to call `list()` again; it is not evidence that data was
persisted, that an ACK completed, or that an OS wake occurred. Compile and
synthetic bridge tests establish protocol behavior only; they are not
physical-radio restart qualification.

- **`MobileHost`** is installed once per process. It holds one platform radio
  and one real core central, `DesktopCentral<ForeignRadio>`, which runs on the
  shared executor (`ubm_desktop::executor::desktop_runtime`). The host outlives
  every JS manager. This is what the following need:
  - iOS state restoration: the OS hands restored peripherals to the process's
    one `CBCentralManager`.
  - Android foreground-service and companion leases.
  - Several managers sharing the platform radio (one GATT owner, one
    CoreBluetooth delegate).
  - Background operation.
- **Identity.** <a id="identity"></a>The shared central names no host: the
  owner that opens it supplies its identity (`ubm_desktop::HostIdentity`,
  `crates/ubm-desktop/src/identity.rs`). `MobileHost` passes
  `MobileIdentity` (`crates/ubm-mobile/src/identity.rs`), which names every
  scope in the formats the legacy React Native backends published (origin/main
  `corebluetooth-attachment-lifecycle.ts` with the React Native identity
  options): backend and adapter generations `"1"` (then `"2"`… per adapter
  reset), backend instance `react-native-{android|apple}-backend-{n}`,
  attachment `{instance}:{backend gen}:{adapter gen}`, adapter
  `android-default-adapter` / `apple-corebluetooth-default-adapter`. Its own
  failures and log lines use `ubm-mobile.host` / `ubm-mobile`. No desktop
  name reaches the wire; `crates/ubm-mobile/tests/golden.rs` and
  `rust-core-wire.golden.test.js` fail on one. Only the generations cross the
  wire; the TypeScript backend names its own instance and attachment in the
  same legacy formats, and its public resource names (peer, scan, connection,
  lease, connection and database generations, database, subscription) in the
  legacy `corebluetooth-*` formats, mapping each public generation to the
  owner's generation that the wire carries (`cg-{n}`, `db-{n}`).
- **`MobileSession`** is one RN manager's lease on the host.
  - Everything it acquires on the shared central is namespaced by session id
    (`s{id}:` for leases and consumers): scan membership, connection leases
    and subscription consumers.
  - `session.dispose` releases exactly those resources.
  - On Apple, module invalidation closes admission for that module and transfers
    its sessions to process-owned cleanup. A failed disposal stays owned and is
    retried on a bounded cadence without another module reload. An explicit
    close and module invalidation share one native disposal attempt; unrelated
    module sessions and the process CoreBluetooth restoration radio remain live.
- **Background leases belong to a background scope.**
  - On Android every session a React Native module instance opens shares
    that module's scope (`nativeOpenSession(…, backgroundScope)`). A
    foreground-service lease outlives the manager that acquired it, any
    session of the scope may update or release it, and module invalidation
    (`nativeReleaseBackgroundScope`) ends it, exactly as the legacy module
    held its leases until `invalidate()`. Another scope never reaches it
    (`ownership.denied`).
  - Android module invalidation closes admission, waits for accepted session
    disposal results, then transfers scope release to the process host. The
    host retries refused session disposals and scope releases until Rust
    confirms release; a React context reload is not required. Each cleanup
    obligation permits only one native attempt in flight.
  - A session opened without a scope (UniFFI, tests) is its own scope, so
    `session.dispose` releases its background leases.
  - Host shutdown releases every scope. A failed release is reported and the
    lease stays held for a retry.
- **Scans are shared.**
  - One physical scan serves every member.
  - A member whose service or address filter the running scan does not cover
    restarts it once with the union filter. Any empty filter makes the union a
    broad scan.
  - Each member still receives only the advertisements that match its own
    filter.
  - Members must use equal Android scan settings. Otherwise the second start
    fails with `scan.already-active`.
- **Restoration.**
  - The adapter reports restored peers with `RadioIngress::Restored`.
  - `peers.restored` lists them, and a `restored` drain record announces them.
    Listing is a read: it never consumes anything.
  - `peers.claim-restored` hands the restored peers no other session has
    claimed to the asking session, once per process. This is the legacy
    rule: the legacy module cleared the process radio's restoration
    identifiers on the first successful adoption
    (`consumeRestorationPeerIdentifiers`). A later claim finds none, and so
    does a claim by another manager, even after the claimant was disposed.
    The TS journal adopts through this op. A second manager's adoption
    therefore replays the adapter record only, as a later legacy attachment
    did.
  - `connection.connect` on a restored peer id adopts it into a core
    connection: the adapter answers `Connect` at once from the live OS link.
  - An app that configures restoration only in its Info.plist gets its
    identity from `restorationIdentity('{}')` (the TurboModule answers the
    configured identity, or `null` when there is none; Android always
    answers `null`). No JS option is needed, as with the legacy module,
    which read the authority when it was initialised.
- **Shutdown** is explicit and belongs to the process owner:
  `nativeShutdownHost()` / `MobileCoreHost.shutdown()`.
  Session and recording cleanup precede central shutdown. When cleanup or
  native-owner proof is unresolved, shutdown returns `release-failed` and the
  binding retains its host and callback route for recovery and retry. A
  `released` record allows the binding to remove that exact host. For the
  current slot protocol is insufficient on its own to prove native-owner
  quiescence. The worktree contains an unadvertised experimental v4
  owner-retirement design, but the sealed production wire is v3 and does not
  claim v4 quiescence on Android or Apple. Until an exact owner-wide proof is
  released and qualified, hosts report `release-failed` instead of claiming
  successful retirement.

The production surface has no path to `ubm-fake-radio`/`StagedDriver`. Three
tests guard this:

- `crates/ubm-mobile/tests/no_fake_radio.rs` runs `cargo tree`;
- `bindings/jni/src/mobile.rs` has a source guard;
- `bindings/uniffi/src/mobile.rs` has a source guard.

## Android scan options

Android `scan.start.platform` carries `reportDelayMs` and `phy` through the Rust
owner and native radio facade. Report delay is a nonnegative integer up to
2,147,483,647 ms; omission or zero uses immediate delivery. Positive values request
OS batching and do not promise an exact delivery time. Native batch callbacks
deliver each constituent advertisement through the same packet path as individual
callbacks, retaining its OS timestamp and data.

Android ingress carries the current `ScanRecord.deviceName` as `localName`.
The OS-cached `BluetoothDevice.name` travels separately as `cachedName` for
directory display; it never renews advertised-name query evidence. A missing
local-name AD field remains null even while that cache contains a name.

The JNI advertisement boundary carries nullable `captureTimestampMs`, converted
from `ScanResult.timestampNanos`, separately from the owner's receipt clock.
Each `adv` drain record has nullable `sourceTimestampMs` and owner `observedAtMs`.
The RN provider projects platform capture time when present, otherwise backend
owner time. `sourceTimestamp.origin` states that choice; its `clockScope` is
scoped to the backend instance and clock kind. JavaScript receipt time remains
`receivedAtMonotonicMs`; consumers must not compare different clock scopes or
subtract source time from JavaScript receipt time. Every member of a native
batch retains its own capture timestamp. Apple has no capture-time ingress and
retains the backend owner timestamp instead.

Android scan-identity JNI v2 uses the positive scan-start request ID as a
canonical decimal token. The adapter captures it in the platform callback
closure before starting the radio; advertisements and failures pass that same
token into the matching host or binding. Rust rejects tokens for retired or
different scans. A callback can therefore arrive before start completion.
A native library without the v2 probe uses the legacy unscoped callbacks,
which cannot fence a delayed callback from a replacement physical scan.
This identity protocol does not negotiate scan-end v2; source failures still
use the v1 terminal in the React Native session facade and do not carry the
platform cause on that wire. The Rust session and scan-specific JNI boundary
now have an experimental per-session scan-end v2 selector. The React Native
modules negotiate against a v1 qualification ceiling, and reject a v2-only
offer. Enabling v2 awaits a reserved terminal in the shared outbox and
completion and qualification of the remaining failure, reset and retirement paths.
Android's scan-failure JNI v3 carries the callback's integer error code with
the scan identity; the Java adapter using this method requires a matching
native library containing that symbol. Android's production process host still
uses the legacy process-wide JNI route; the binding-scoped selector and scan
ingress routes are exercised synthetically but are not its production owner.
Replacing that route requires migrating the entire callback and session surface
to the same binding identity, including retained cleanup and continuation paths.

Public `scan({observation:{includeRawAdvertisement:true}})` exposes the owned
combined Android scan record as `rawAdvertisement`, with field provenance and
truthful absence/unavailability. It does not claim separate advertising and
scan-response PDUs. The raw payload counts toward the observation byte budget;
each subscriber owns its copy. Omission or false leaves this opt-in field out.

Scan PHY values are `all-supported`, `1m` and `coded`. An explicit PHY requires
`legacy:false` and API 26+; coded requires adapter support. Android's own builder
and scan-start refusals retain their platform reason. Apple rejects these Android
settings. The platform API and batch callback are documented in the
[Android ScanSettings reference](https://developer.android.com/reference/android/bluetooth/le/ScanSettings.Builder)
and [ScanCallback reference](https://developer.android.com/reference/android/bluetooth/le/ScanCallback).
Native facade signatures and generated bindings must match the consumer's current
build identity; refresh them through the canonical native consumer commands.

## Threading and wakeups

- **Rust → platform.** `PlatformRadio::submit` is called from executor
  threads. It must not block: post to the adapter's own thread or queue.
  Answer each request exactly once with `complete(requestId, completion)`.
  Answering synchronously inside `submit` is allowed.
- **Platform → Rust.**
  - `complete` and `ingest` never block. They push into bounded queues or
    oneshots.
  - A completion for a request that was cancelled or abandoned is counted in
    `lateRadioCompletions`. It is never silently discarded.
  - A completion with the wrong shape for its request fails that request with
    `protocol.malformed`.
- **Wake arming.**
  - While a session's outbox is empty and armed, the first record disarms it
    and calls `WakeSink.wake(sessionId)` once.
  - JS then drains with `drain(256, 65536)` until `more` is false and its
    backlog is empty (see Delivery).
  - A drain that empties the outbox re-arms it, then re-checks. A record that
    raced in makes the drain answer `more: true` and wakes no one, so no
    wakeup is lost.
  - An idle session costs zero calls and zero wakes (tested).
  - The React Native router releases single-flight ownership when its loop
    exits, before its promise settles. A wake or stop queued by the final
    delivery must start a new drain rather than set a rerun flag on a loop
    that already ended. Starting a flight installs ownership before invoking
    the native boundary, including synchronous failure.
- **Delivery.** Data records (`adv`, `value`) reach JS one per native→JS
  task, as the legacy boundary delivered one native callback per record. A
  stream reader re-arms through several promise hops, so data records emitted
  in one synchronous loop overflow a `latest` (one-item) stream before its
  reader runs.
  - Taken records wait in a FIFO backlog. Each pass delivers the backlog up
    to, not including, its second data record. Control records keep their
    drained order and their neighbours: a `link` and the `stream-end`s behind
    it are delivered in one pass.
  - The boundary before the next pass is the next drain call, which takes one
    record (`drain(1, 65536)`) while a backlog remains, so the backlog never
    grows. A TurboModule promise resolves through the JS call invoker as a
    task of its own (bridgeless `RuntimeScheduler`), and it runs while the app
    is in the background.
  - No JS timer is a boundary. React Native 0.86 timers stop with the host:
    Android `JavaTimerManager` fires only on Choreographer frames and skips
    them while the host is paused; iOS `RCTTiming` runs on `CADisplayLink`,
    which it stops in the background. A `setTimeout(0)` boundary held
    notifications ~26 s with the screen off. Bridgeless `setImmediate` is a
    `queueMicrotask` shim, which is not a task boundary.
  - Cost: one extra drain call per data record after the first in a burst,
    the same count as legacy's one native event per record (an ECG stream at
    130 Hz is 130 calls/s).
  - Stopping the drain (destroy) runs after `session.dispose`; the owner keeps
    its outbox, and the router drains and delivers every record it still
    holds before it resolves. A value whose consumer was released meanwhile
    surfaces as the `unmatched-notification` diagnostic warning, never
    silently. A drain failure delivers the backlog before every stream ends
    with the failure.

## Envelope and codec

`invoke(op, argsJson, completion)` validates the arguments synchronously. Every
rejection happens before any effect. The completion receives exactly one of
these:

```json
{"ok":true,"value":…}
{"ok":false,"error":{"code","domain","operation","detail","platform"},"commit":null|"not-dispatched"|"uncertain","retryability":"never"|"caller-decides"}
```

- **`platform`** is the radio's own error identity, or `null` when the
  failure did not come from the radio: `{domain,code,message,metadata}`, with
  integer, text or boolean metadata values (finding 113). It is legacy React
  Native's identity (4.x `rn-android-boundary.ts` `nativeOperationFailure`):

  | Platform failure                                                                                                                          | `code` / `domain`                       | `platform`                                                                                                                             |
  | ----------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
  | Android GATT status, busy or other radio failure                                                                                          | `platform.failure` / `platform`         | `{domain:"android", code:<legacy native code of the verb>, metadata:{androidGattStatus}}` (status only when the platform reported one) |
  | Link loss: Android `not-connected` or GATT status 19; Apple `not-connected`                                                               | `connection.lost` / `connection`        | Android `{domain:"android", code:"connectionLost", …}`; Apple the `NSError` domain and code (owned radio 1016/1020, `CBErrorDomain` 7) |
  | Apple radio failure                                                                                                                       | `platform.failure` / `platform`         | the `NSError` domain and decimal code, else `{domain:"corebluetooth", code:<legacy native code of the verb>}`; `metadata:{}`           |
  | Refused for lack of security on a GATT operation: Android GATT 5/8/12/15/137, Apple `CBATTErrorDomain` 5/8/12/15 or `CBErrorDomain` 14/15 | `platform.security` / `platform`        | as above                                                                                                                               |
  | A failed `connection.connect` (any radio failure above)                                                                                   | `connection.failed` / `connection`      | as above                                                                                                                               |
  | A link operation cut off while the app's own release was underway                                                                         | `operation.disconnected` / `connection` | as above, when the platform answered first                                                                                             |
  | Adapter state read failure                                                                                                                | `adapter.unavailable` / `adapter`       | as above                                                                                                                               |
  | cancel, permission, adapter state, stale path, unknown peer, unsupported                                                                  | their contract codes                    | `null`                                                                                                                                 |

  The security, connect and release rows are the one-name-per-event rules
  of 5.0 (`docs/UNIFIED_SEMANTICS.md`), applied by the core for mobile and
  desktop alike. The legacy native codes per verb are `RequestKind::android_native_code` and
  `apple_native_code` in `crates/ubm-mobile/src/radio.rs`, for example
  `readFailed`, `writeFailed`, `subscriptionFailed`, `connectionFailed`. The
  React Native provider hands `platform` on as the error's platform detail
  `{domain, code, safeMessage, metadata}`.

- **`commit`** is non-null for `gatt.write`, `gatt.write-when-ready` and `gatt.write-descriptor` only:
  - `not-dispatched`: the platform never received the write, or the platform
    answered `Failed{dispatched:false}` (refused before sending, e.g. a full
    write-without-response queue or an oversize value).
  - `uncertain`: the write was submitted. This applies to an abort or timeout
    after submission, and to a GATT failure after dispatch.
- **`retryability`** is on every failure envelope: the owner's own answer
  (`DesktopError::retryability`), which the provider reports unchanged and
  never re-derives from the code. A write whose `commit` is `uncertain` is
  always `never`; the TS parser refuses an envelope that says otherwise.
  A `connection.connect` whose link the platform could not establish —
  Android GATT status 133, 62 (HCI 0x3E) or 147, CoreBluetooth
  `CBErrorDomain` 6 (`connectionTimeout`) or 10 (`connectionFailed`) — is
  `caller-decides` with the platform's answer kept (owner decision, 5.0;
  the same rule answers the desktop hosts, `is_transient_establishment_failure`
  in `crates/ubm-desktop/src/errors.rs`). The owner never retries it.
- **Bytes** travel as strict RFC 4648 §4 padded base64 in `…B64` fields.
  - Whitespace, the URL alphabet and non-zero pad bits are all rejected.
  - Length is checked before decoding: at most `4*ceil(524288/3)` characters,
    otherwise `bytes.too-large`.
  - Args text over 1 MiB is `bytes.too-large` before parsing.
- **Key sets are exact.** A missing or unknown key is `argument.invalid`.
- **Integers** are safe integers. Fractions are refused, never rounded.
- **Budgets** travel as a relative `budgetMs`, measured from the moment the
  owner received the call (fix-plan decision 2). `null` or absent means the
  liveness backstops apply: `LIVENESS_OP` 120 s, `LIVENESS_CLEANUP` 10 s and
  `LIVENESS_SCAN_START` 30 s. A `connection.connect` without a budget has no
  backstop (finding 112): like legacy Android `autoConnect` and a pending
  CoreBluetooth connect, it waits until the OS answers or it is cancelled.
  The same holds for the waits on the user or the OS (finding 123):
  `security.pair`, `security.cancel-pairing` and `companion.associate`.
  Legacy waited for the bond dialog, its cancellation and the companion
  chooser without a deadline.
  - Every other op keeps its backstop, because it is either an immediate
    platform readout or a link exchange that a link loss ends:
    `adapter.state`, `peers.bonded`, `security.state`, `background.*`,
    `connection.rssi`/`effective-mtu`/`request-mtu`/`request-priority`/`read-phy`/`request-phy`/`maximum-write-length`/`write-readiness`,
    `session.reconcile`, and the core's discover and GATT verbs.

## Op table

Ordered capacity recovery is negotiated separately with
`gatt.ordered.capacity.version` (revision 1). The session owner can call
`gatt.ordered.increase-capacity` with its peer, collection, exact
`sourceGeneration`, `maxBytes`, and `wireVersion: 1`. The new limit must be
at least the current one and at most 4,194,304 bytes. The reply contains the
previous and new limits and the supported maximum. The same limit is an
idempotent retry. The existing queue, terminal, cleanup debt and native batch
offset stay in place; a wake re-drives the retained batch. The limit accounts
for variable evidence allocations and is not an RSS bound.

This does not yet recover records exceeding the maximum queue budget or the
1 MiB ordered wire representation, and such records can still block final
drain and cleanup. No bounded extraction transport is available yet.

`scan.start` additionally accepts optional `lifetimeMs`, a positive integer
bounded like `budgetMs`. It is measured from native request receipt and bounds
both admission and the resulting membership. `budgetMs` alone still bounds
admission only. The React Native provider forwards its one remaining deadline
budget as both fields; it does not depend on JavaScript timers to end a scan.
Native expiry releases that membership and emits `scan-end` with
`operation-timed-out`; any refused physical stop remains process-owned cleanup
debt. A terminal arriving before the start response is reconciled against the
returned membership identity, with bounded provisional storage. Shared JS
consumers receive the same terminal. JavaScript promise delivery can still be
delayed by host suspension, and `find` checks its original deadline before
returning a queued selected peer.

`session.quiesce` returns `pending` while this session has scan observations
or a scan failure captured before the cutoff but still owned by ingress, or
while the cutoff cannot be acquired immediately. The caller may retry; a held
producer is not evidence of a seal. Continuation claim preparation reports this
as `lifecycle.invalid-state` with `caller-decides` retryability; it retains the
selected claim mode and does not drain or publish a claim until the cutoff
seals. Once those records have been routed in order, the operation returns `sealed` with the existing after-cutoff loss
counters. A scan terminal captured after that cutoff is not emitted into the
sealed collection. Native scan-stop cleanup remains a separate outcome and a
seal does not prove that cleanup completed.

`selector` is
`{serviceUuid, serviceOccurrence, characteristicUuid, characteristicOccurrence}`.
Descriptor ops add `descriptorUuid` and `descriptorOccurrence`. Occurrences
are required. UUIDs are canonicalised by the core.

`operationId` is caller-minted. It registers before the first await, and
`op.cancel` targets exactly that operation.

Every invoke whose `operationId` names a new operation also carries
`admission`: a positive integer, strictly increasing per session in the
order the client sends invokes (legacy's dispatch epoch). `scan.stop`'s
`operationId` names a scan membership and carries none; `op.cancel` carries
its target's. An admission at or below the highest one the session has seen
is `argument.invalid`, and so is an `operationId` without one (or the
reverse). The owner consumes an admission when the invoke arrives, even if
it then refuses it. The keys are not listed again in each row below.

The "Δ vs spec §2" column marks where this table departs from the original
spec.

| op                                                               | args (`?` optional)                                                                                                                                                                                                                                        | ok `value`                                                                                                                                                                                                                                                                                                                                                                                                        | Δ vs spec §2                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| ---------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `adapter.state`                                                  | `{}`                                                                                                                                                                                                                                                       | `{availability,authorization,power,safeReason,updatedAt,backendGeneration,adapterGeneration}`, read from the platform (`AdapterState` request). Generations are the core attachment's, named by the owner's [identity](#identity): `"1"` at open, as legacy React Native reported them.                                                                                                                           | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `counters.describe`                                              | `{}`                                                                                                                                                                                                                                                       | `{counters:{13 keys},native:{pendingRadioRequests,liveOps},process:{counters:{13 keys},native:{nativeGattAdmissions,acquiredGattTransports,pendingGattAcquisitions,pendingRadioRequests,lateRadioCompletions,ingressDrops:{advertisement,notification,control},liveOps,connectSections}}}`. `counters`/`native` describe this session; `process` describes the whole owner. Answered after `session.dispose` too. | see [Counters](#counters)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `scan.start`                                                     | `{serviceUuids[],duplicatePolicy:"all",operationId,deviceAddresses?[],platform?{mode?,callbackType?,legacy?,phy?,reportDelayMs?},budgetMs?,lifetimeMs?}` (Android report delay and PHY are admitted subject to the runtime API/hardware constraints above) | `{operationId}`, the session's **membership** id (`s{n}-scan-{k}`)                                                                                                                                                                                                                                                                                                                                                | `timeoutMs` → `budgetMs` + `lifetimeMs` (one receipt-based budget; admission + membership). Adds `deviceAddresses` and Android `platform`: on Apple either one is `capability.unsupported`. `callbackType:"match-lost"` is `capability.unsupported`. `duplicatePolicy` other than `all` is `capability.unsupported` (first/merged are applied above the radio).                                                                                                                                                                                                                                                                                  |
| `scan.stop`                                                      | `{operationId,budgetMs?}`                                                                                                                                                                                                                                  | cleanup record. A stop failure keeps the membership (retry). An accepted stop still reports released if native expiry retires that exact membership while it waits for shared scan cleanup.                                                                                                                                                                                                                       | an id not active when the stop begins → `lifecycle.invalid-state` (detail `scan-not-active`; the contract has no `scan.not-active` code)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `peers.resolve`                                                  | `{reference:{opaqueId,version?,backendId?,scope?}}`                                                                                                                                                                                                        | peer record \| `null`                                                                                                                                                                                                                                                                                                                                                                                             | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `peers.known`                                                    | `{}`                                                                                                                                                                                                                                                       | `[peer record]`                                                                                                                                                                                                                                                                                                                                                                                                   | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `peers.bonded`                                                   | `{operationId,budgetMs?}`                                                                                                                                                                                                                                  | `[peer record]` (`source:"system-bonded"`)                                                                                                                                                                                                                                                                                                                                                                        | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `peers.restored`                                                 | `{}`                                                                                                                                                                                                                                                       | `[peer record]` (`source:"restored"`)                                                                                                                                                                                                                                                                                                                                                                             | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `peers.claim-restored`                                           | `{maxPeers}`                                                                                                                                                                                                                                               | `{peers:[peer record]}`: the restored peers no session claimed before, now claimed by this one (once per process). More unclaimed peers than `maxPeers` → `bytes.too-large` with nothing claimed. Android → `capability.unsupported`                                                                                                                                                                              | **new** (PR210-52)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `connection.connect`                                             | `{peerId,lease,operationId,budgetMs?,intent?:"direct"\|"when-available",transport?:"auto"\|"le",preferredPhy?:["le-1m"\|"le-2m"\|"le-coded"]}`                                                                                                             | `{peerKey,connectionGeneration}`                                                                                                                                                                                                                                                                                                                                                                                  | `when-available` = Android `autoConnect` (`auto_connect: true`). On Apple it is a pending CoreBluetooth connect for a known peer (`auto_connect` stays false) until that peripheral is available; it does not reconnect after the link drops. `preferredPhy` (PR210-54): on Android the link is established on those PHYs (`connectGatt(…, TRANSPORT_LE, phyMask)`, API 26+); it is refused with `capability.unsupported` (`connection.connect.preferred-phy`) before any effect on Apple, with `when-available` (Android ignores the connect PHY with `autoConnect`), and when the link is already up. The radio refuses API < 26 the same way. |
| `connection.disconnect`                                          | `{peerId,lease,budgetMs?,operationId?}`                                                                                                                                                                                                                    | cleanup record. A failure answers `release-failed` and keeps the lease for retry. A lease an adapter loss ended answers `released` once, as legacy's adapter-loss cleanup left it.                                                                                                                                                                                                                                | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `connection.rssi`                                                | `{peerId,lease,operationId,budgetMs?}`                                                                                                                                                                                                                     | `{rssi}` (core-admitted: foreign lease → `ownership.denied`)                                                                                                                                                                                                                                                                                                                                                      | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `connection.effective-mtu`                                       | `{peerId,lease,operationId,budgetMs?}`                                                                                                                                                                                                                     | `{mtu\|null}` (Android)                                                                                                                                                                                                                                                                                                                                                                                           | **new**, Apple answers `{mtu:null}` (unobserved ATT MTU; not unsupported and not a write length plus 3)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `connection.request-mtu`                                         | `{peerId,lease,mtu:0..517,operationId,budgetMs?}` (below 23 goes to the platform, which refuses it: `platform.failure` `requestMtuFailed`, as legacy)                                                                                                      | `{mtu}`                                                                                                                                                                                                                                                                                                                                                                                                           | **new**, Apple → unsupported                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `connection.request-priority`                                    | `{peerId,lease,priority:"low-power"\|"balanced"\|"high-throughput",operationId,budgetMs?}`                                                                                                                                                                 | `{accepted}` (dispatch acceptance only)                                                                                                                                                                                                                                                                                                                                                                           | **new**, Apple → unsupported                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `connection.control-capabilities`                                | `{}`                                                                                                                                                                                                                                                       | `{subrate:boolean}`                                                                                                                                                                                                                                                                                                                                                                                               | Native runtime probe; Apple false, Android SDK 36.1+ public integer-status API.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `connection.request-subrate`                                     | `{peerId,lease,mode:"default"\|"low-latency"\|"low-power"\|"high-throughput",operationId,budgetMs?}`                                                                                                                                                       | `{accepted}`                                                                                                                                                                                                                                                                                                                                                                                                      | Owned request; Apple and older Android unsupported. BluetoothStatusCodes failures keep their numeric status separately from GATT status.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `connection.read-phy`                                            | `{peerId,lease,operationId,budgetMs?}`                                                                                                                                                                                                                     | `{tx,rx}`                                                                                                                                                                                                                                                                                                                                                                                                         | **new**, Apple → unsupported                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `connection.request-phy`                                         | `{peerId,lease,operationId,tx?,rx?,budgetMs?}` (at least one, else `argument.invalid` in the `connection` domain, as legacy)                                                                                                                               | `{accepted,observation:{tx,rx}\|null}`                                                                                                                                                                                                                                                                                                                                                                            | **new**, Apple → unsupported                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `connection.maximum-write-length`                                | `{peerId,lease,mode:"with-response"\|"without-response",operationId,budgetMs?}`                                                                                                                                                                            | `{maximumWriteLength}` (1..512): the platform's `ReadWriteLimits` answer for `mode`, bounded by the ATT maximum attribute value through the core's `connection_maximum_write_length`, the limit every `gatt.write` of that mode is admitted against. Core-admitted: foreign lease → `ownership.denied`; a withheld platform answer → `capability.unavailable`. No discovered database is needed.                  | **new** (5.0 `gatt:maximum-write-length`), both platforms                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `connection.write-readiness`                                     | `{peerId,lease,operationId,budgetMs?}`                                                                                                                                                                                                                     | `{ready}`: CoreBluetooth `canSendWriteWithoutResponse`. Later edges arrive as drain `t=readiness`.                                                                                                                                                                                                                                                                                                                | **new** (Apple `gatt:write-without-response-readiness`). Android → `capability.unsupported`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `security.state`                                                 | `{peerId,operationId?,budgetMs?}`                                                                                                                                                                                                                          | `{bond,encryption,authentication,secureConnections,pairingPossible}`                                                                                                                                                                                                                                                                                                                                              | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `security.pair`                                                  | `{peerId,transport:"auto"\|"le",operationId,budgetMs?}`                                                                                                                                                                                                    | `{outcome:"paired"\|"already-paired"\|"rejected",state}`. `auto` on an already-bonded peer runs no ceremony (legacy rule).                                                                                                                                                                                                                                                                                        | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `security.cancel-pairing`                                        | `{peerId,operationId?,budgetMs?}`                                                                                                                                                                                                                          | `{state:"requested"}`                                                                                                                                                                                                                                                                                                                                                                                             | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `gatt.discover`                                                  | `{peerId,lease,operationId,budgetMs?}`                                                                                                                                                                                                                     | `{connectionGeneration,databaseGeneration,services:[…]}` from the core's `discovered_paths`                                                                                                                                                                                                                                                                                                                       | The database registers whole or the discovery fails; nothing is skipped. A malformed platform UUID fails `protocol.malformed` (`discovery.snapshot.uuid`), a database past the ATT handle space `capability.limited` (`discovery.database-bound`), as the legacy backends failed                                                                                                                                                                                                                                                                                                                                                                 |
| `gatt.read`                                                      | `{peerId,selector,operationId,budgetMs?}`                                                                                                                                                                                                                  | `{valueB64,provenance}`                                                                                                                                                                                                                                                                                                                                                                                           | no `lease` (core reads are not lease-scoped); `provenance` is the radio's own answer: `read-response` (Android `onCharacteristicRead`; CoreBluetooth while the characteristic cannot notify) or `read-or-notification` (CoreBluetooth while it can notify: the value may be a notification). A reply without it is `protocol.malformed`                                                                                                                                                                                                                                                                                                          |
| `gatt.read-descriptor`                                           | `{peerId,selector,operationId,budgetMs?}`                                                                                                                                                                                                                  | `{valueB64}`                                                                                                                                                                                                                                                                                                                                                                                                      | no `lease`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `gatt.write` / `gatt.write-when-ready` / `gatt.write-descriptor` | `+{valueB64,mode}`                                                                                                                                                                                                                                         | `{commitState:"confirmed"}` with-response / `"unknown"` without                                                                                                                                                                                                                                                                                                                                                   | descriptor `without-response` → unsupported; readiness helper requires `without-response` and a native readiness capability                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `gatt.subscribe`                                                 | `{peerId,selector,consumer,operationId,deliveryMode?,budgetMs?}`                                                                                                                                                                                           | `{consumer,delivery:"notification"\|"indication"\|"unknown"}`                                                                                                                                                                                                                                                                                                                                                     | see [Delivery modes](#delivery-modes)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `gatt.unsubscribe`                                               | `{peerId,selector,consumer,operationId,budgetMs?}`                                                                                                                                                                                                         | `{state:"released",physicalDisabled}`. A failure keeps the consumer (L7). A consumer an adapter loss ended answers released once.                                                                                                                                                                                                                                                                                 | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `background.acquire`                                             | `{kind:"connected-device",reason,operationId?,budgetMs?}`                                                                                                                                                                                                  | `{leaseId}`                                                                                                                                                                                                                                                                                                                                                                                                       | **new** (replaces the legacy protocol-control `acquireBackground`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `background.release`                                             | `{leaseId,budgetMs?}`                                                                                                                                                                                                                                      | cleanup record                                                                                                                                                                                                                                                                                                                                                                                                    | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `background.update-notification`                                 | `{leaseId,title,body?,budgetMs?}`                                                                                                                                                                                                                          | `{state:"updated"}`                                                                                                                                                                                                                                                                                                                                                                                               | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `companion.associate`                                            | `{name?,serviceUuid?,operationId?,budgetMs?}`                                                                                                                                                                                                              | `{source:"associated",associationId,peerId\|null,displayName\|null}`                                                                                                                                                                                                                                                                                                                                              | **new**, Apple → unsupported                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `op.cancel`                                                      | `{operationId,admission}` (the target's)                                                                                                                                                                                                                   | `{state:"cancellation-requested"\|"already-terminal"}`                                                                                                                                                                                                                                                                                                                                                            | see [Cancellation](#cancellation)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `session.reconcile`                                              | `{}`                                                                                                                                                                                                                                                       | `{adapter,links,subscriptions,security,restored,scan}`, see [Control-record loss](#control-record-loss)                                                                                                                                                                                                                                                                                                           | **new**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `session.dispose`                                                | `{}`                                                                                                                                                                                                                                                       | cleanup record `{state:"released"\|"release-failed",failures:[{resourceKind,code,domain,operation,detail}]}`                                                                                                                                                                                                                                                                                                      | `resourceKind` ∈ `scan`, `subscription`, `connection`, `background` (`background` only for a session that is its own background scope)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |

`scan.take`, `notifications.take` and `events.take` are removed. Data flows
through `drain` only.

A **peer record** is
`{peerId,name,rssi,source,reachability,connection,bond,lastSeenAtMonotonicMs}`.
This extends spec §2 with `source`, `reachability` and `bond`, per
COORDINATION #3.

- `connection` is `connected` from the core, and `disconnected` for a
  terminal core connection.
- Otherwise `connection` is `unknown`.
- `reachability` is `reachable` only while connected.
- `bond` comes from the last security fact.

## Drain records

Adapter observations retain unknown power or availability as unmeasured facts;
neither implies a resetting adapter or advances the attachment generation.
Initial central creation may report unknown while an explicit native operation
waits for readiness under its original deadline. Actual resetting, powered-off,
unsupported/unavailable and blocking authorization still trigger owned loss
cleanup; the platform snapshot remains observable in the adapter record.

A failed drain terminates readiness watches with its original source error,
including watches whose initial probe is still pending. That local terminal
does not wait for native cancellation or disconnect cleanup. Refused cleanup
remains owned by the native admission/session until completion or disposal;
a late probe answer cannot reopen the watch. Further readiness acquisitions on
that failed source return the retained error before dispatching a new probe.

Every `adv.operationId` is the native scan membership that accepted that
observation, not the caller's start-operation identifier. Its required
`startOperationId` separately names the exact `scan.start` request. Consumers
can therefore route early observations into that request's existing bounded
provisional stream before its membership response arrives, without a second
queue or matching by peer identity. Once admitted, consumers require the
membership identity and route only to that active membership. Records
queued by a retired membership cannot become observations of a later scan,
even when its peer and native session are unchanged. This required private
field is part of the coordinated source/build-identity seal; there is no
legacy identity-free advertisement fallback.

`drain(maxItems, maxBytes)` answers `{more, records, controlLost}`. Every
record carries an `ordinal` that increases monotonically within the session.
`controlLost` is the cumulative count of control records ever refused past
the control queue's cap (X-R5): a running total, not a per-call delta, so a
drain that keeps arriving behind data still exposes the gap within a bounded
number of drains, without waiting for the queues to empty.

| `t`                | fields                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | Δ                                                                                                                                                                                                                  |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `adv`              | `operationId,startOperationId,peerId,localName,rssi,txPower,serviceUuids,manufacturerData[{companyId,payloadB64}],serviceData[{uuid,payloadB64}],connectable,solicitedServiceUuids,overflowServiceUuids,appearance,rawRecordB64,observedAtMs,sourceTimestampMs`. `sourceTimestampMs` is nullable platform capture time in milliseconds; `observedAtMs` is the owner clock. Empty collections → `null`; `connectable`, `appearance` (0..65535) and `rawRecordB64` are `null` when the platform does not report them. | adds `connectable`, `solicitedServiceUuids`, `overflowServiceUuids` (legacy CoreBluetooth advertisement parity), and `appearance`/`rawRecordB64` (legacy Android parity, PR210-69; CoreBluetooth reports neither)  |
| `scan-end`         | `operationId` (membership), `reason`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | emitted with `source-failed` when the OS stops the scan or a widening restart fails                                                                                                                                |
| `value`            | `consumer,valueB64,delivery`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | —                                                                                                                                                                                                                  |
| `peer-source-loss` | `consumer,peerId,generation,skippedRecords`                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | Ordered with values. Generation and known skipped source-record counts are decimal strings; `skippedRecords:null` means unknown. The count is peer-scoped and must not be added to per-characteristic loss totals. |

| `stream-end` | `consumer,reason:"overflow"\|"invalidated"\|"closed"\|"source-failed",droppedItems,droppedBytes,error?,evidence?` | `error` is valid only with `source-failed`; committed `subscription` evidence is valid with every terminal reason and is forwarded intact to the terminal stream for hydration. |
| `adapter` | `state` (as `adapter.state`) | from platform `AdapterState` ingress |
| `link` | `peerId,connectionGeneration,databaseGeneration\|null,reason:"local"\|"peer"\|"adapter"` | — |
| `db-changed` | `peerId,connectionGeneration,databaseGeneration` | `databaseGeneration` is the generation the change invalidated; the database is undiscovered until the next `gatt.discover` |
| `ingress-drop` | `class:"advertisement"\|"notification"\|"control",count` | consecutive drops of one class coalesce |
| `readiness` | `peerId,connectionGeneration\|null,ready` | **new**. Apple `peripheralIsReady(toSendWriteWithoutResponse:)`. A null generation is not applied to open watches. |
| `security` | `peerId,state` | **new** |
| `restored` | `peers:[{peerId,name,connected}]` | **new** |

A `value` may additionally carry `provenance` (`notification`, `read-or-notification`, or `unknown`) and the paired `sourceGeneration` and `sourceOrdinal` decimal strings. These identify the native source observation independently of the optional clock receipt; absence means unavailable and never implies a timestamp.

Apple samples the callback clocks at `didUpdateValueFor` with Dispatch uptime.
Android samples at `onCharacteristicChanged` with elapsed realtime. The paired
UTC and monotonic values are milliseconds. Each native clock has a process-scoped
identity. Deferred graph changes, pending acknowledgements and JS stalls must
not move the timestamp to drain time. Direct ordinary Rust ingress without a
platform sample retains its host receipt. Ordered values from an unstamped
source omit the field. See [ordered notification timing and the native row
revision](UNIFIED_SEMANTICS.md#ordered-notification-collections).

These fields belong to individual subscription records; they do not themselves
provide an ordered collection across characteristics. `ubm-mobile-wire/3`
does provide the connection-owned `gatt.ordered.*` operation family: reserve,
open, status, poll, acknowledge/discard, close, and final group acknowledgement
or forgetting. That family negotiates its own ordered-group protocol version
(`gatt.ordered.version`, currently `2`) and requires the native
connection-owned route to be installed before any member is enabled. Consumers
must use that family rather than merge individual subscription streams by
`sourceGeneration`/`sourceOrdinal`; the latter have neither group lifecycle nor
complete group loss/cleanup semantics.

Ordering per peer:

1. values that arrived before a lifecycle transition;
2. the transition record (`link` / `db-changed`);
3. the `stream-end` it caused.

The outbox has two bounded queues:

- **data** (`adv`, `value`): 2048 items and 4 MiB. On overflow, a value
  stream ends with `stream-end overflow`, and an advertisement counts in
  `ingress-drop`.
- **control**: 1024 items. On overflow, records count and surface as one
  `ingress-drop{class:"control"}` once the earlier records have drained.

### Control-record loss

A lost control record is re-read, never inferred. The React Native provider
watches the drain response's cumulative `controlLost` and calls
`session.reconcile` as soon as it increases — a prompt reconcile that does not
wait for the in-band `ingress-drop{class:"control"}` record to drain behind
whatever data is ahead of it. `session.reconcile` answers every fact a control
record carries from the owner's own state (the adapter is re-read from the
platform):

- `adapter`: the adapter state (as `adapter.state`).
- `links`: every link the owner holds connected
  `{peerId,connectionGeneration,state:"connected",reason:null,databaseGeneration,databaseChange,databaseState}`,
  where `databaseChange` is the generation the latest `db-changed` on this
  link invalidated (else `null`), plus the latest link end per peer
  `{…,state:"ended",reason,databaseGeneration,databaseChange:null,databaseState:null}`,
  which is what its `link` record said. A held generation the owner reports
  neither connected nor ended was ended by an earlier record that was also
  lost, for example before a reconnect under a new generation.
- `subscriptions`: this session's consumers, `{consumer,state:"live"}` or
  `{consumer,state:"ended",reason,droppedItems,droppedBytes}` (what its
  `stream-end` said). An ended consumer is kept until it is unsubscribed or
  the session is disposed.
- `security`: the last security report per peer (`{peerId,state}`).
- `restored`: the restored peers (as the `restored` record).
- `scan`: this session's scan membership, or `null`.

The React Native provider turns each difference into the transition the lost
record would have caused: `link` ended (`disconnected`/`connection-lost`),
database invalidation, `stream-end` with its reason and drop counts,
`bond-security-changed`, `restoration-received`, and `scan-end`
`source-failed`. A platform fact the ingress queue refused before the owner
saw it (a radio-side `ingress-drop`) is counted, but the owner cannot re-read
what it never received.

An exceptional `scan.stop` failure classified by its structured scan domain,
operation and `lifecycle.invalid-state` code triggers this authoritative reconcile
before cleanup is settled. An absent membership confirms release for the exact
membership admitted before the snapshot; a membership still present remains
owned and retryable. A failed reconcile is retained alongside the original stop
failure, and other stop refusals do not trigger this read. A confirmed absent
membership settles expected native-expiry cleanup without a warning; unexpected
late platform refusals remain diagnostic history.

## Cancellation

- **Live id.** The op's `OpTicket` is cancelled through
  `DesktopCentral::cancel`.
  - Before core admission, the request is recorded and the op ends
    `operation.aborted` with no radio call.
  - After admission, exactly that core op is cancelled.
  - Dropping the radio wait calls `PlatformRadio.cancel(requestId)` exactly
    once.
  - An op the core queued behind another op on the same link is cancelled
    in the queue, so it never reaches the radio.
- **Exact classification (finding 109).** Without a live operation of that
  id and admission, the answer follows from the admission alone, with no
  memory of finished operations:
  - at or below the highest admission the session has seen: the operation
    was admitted and has ended, so the answer is `already-terminal`;
  - above it: the invoke has not arrived yet. The answer is
    `cancellation-requested`, and when that invoke arrives it fails
    `operation.aborted` with no effect. Pending cancels are kept only above
    the highest admission and dropped as it passes them.
  - An admission more than 65,536 (`ADMISSION_WINDOW`) above the highest is
    `argument.invalid`. A client assigns admissions in send order, so a
    cancel can only precede invokes it has already sent.
  - A live id named with a different admission is `argument.invalid`.
- **Client side (React Native provider).** It tracks every cancellable
  operation until it settles. A cancel of a settled operation answers
  `already-terminal` locally. One that has not been sent yet is refused
  locally when it would be sent: `operation.aborted`, and nothing reaches
  the owner. One that was sent is cancelled on the owner with its
  admission.

## Memory bounds

Every queue and memory the mobile owner keeps is bounded; each bound is at
least legacy React Native's. Legacy queued 512 records and 1 MiB per binding
across every record class (Android `UnifiedBleProtocolJsiBinding.cpp`, Apple
`UnifiedBleProtocolAppleExecutionState.hpp`), capped one control record at
256 KiB and one binary payload at 512 KiB, and held 1024 pending operations
per attachment. Tested in `crates/ubm-mobile/tests/caps.rs` and
`tests/session.rs`.

| Bound                                                  | Value                                                                                   | Past it                                                                                                                                                                                                                                                               |
| ------------------------------------------------------ | --------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Platform ingress, advertisements                       | 512                                                                                     | the new one is refused and counted (`ingress-drop`)                                                                                                                                                                                                                   |
| Platform ingress, notifications                        | 1024 values and 1 MiB                                                                   | the new one is refused and counted                                                                                                                                                                                                                                    |
| Platform ingress, control facts                        | 512                                                                                     | the new one is refused and counted                                                                                                                                                                                                                                    |
| Session outbox, data (`adv`, `value`)                  | 2048 records and 4 MiB                                                                  | value stream ends `stream-end overflow`; advertisement counted                                                                                                                                                                                                        |
| Session outbox, control                                | 1024 records                                                                            | counted; one `ingress-drop{class:"control"}`, then `session.reconcile`                                                                                                                                                                                                |
| Host signal queue, between ingress and the pump (X-R6) | 1024 signals                                                                            | current-state facts (adapter, security, restored set, scan outcome, reset, ingress-drop counts) merge per scope, latest wins; lifecycle transitions never coalesce; past the bound they are counted and the pump broadcasts the overflow, driving `session.reconcile` |
| Args / envelope text                                   | 1 MiB                                                                                   | `bytes.too-large` before parsing                                                                                                                                                                                                                                      |
| One operation's bytes                                  | 512 KiB (`MAX_OPERATION_BYTES`)                                                         | `bytes.too-large`                                                                                                                                                                                                                                                     |
| Cancellation state                                     | the highest admission, plus pending cancels above it (at most `ADMISSION_WINDOW` apart) | see [Cancellation](#cancellation)                                                                                                                                                                                                                                     |
| Link ends, database changes kept for reconcile         | one per peer                                                                            | replaced by the peer's next                                                                                                                                                                                                                                           |

Sessions per host, subscriptions per session, scan members and in-flight
radio requests have no owner-side count: the core's own bounds apply
(`CentralConfig::default()`). A drain call takes at most the requested items
and bytes but always at least one record, so no record is too large to drain.

## Android notification ownership and source failure

Android arms notification staging before enabling the local registration. Values accepted for one characteristic drain in order through activation; a full staging queue reports lost notification records through the host-global ingress-drop path. That report indicates source loss, not which individual consumer lost a value or how many bytes it lost. It does not establish an order across characteristics. If an enable fails or is cancelled before activation, staged observations that cannot be delivered are accounted as loss before the setup result settles.

A notification delivery failure is separate from a known dropped record. It carries the characteristic instance and the originating enable epoch, and ends that source with `source-failed` after already admitted values drain. When a structured source error is available, the stream-end record carries it in `error`; other terminal reasons do not carry that field. Android preserves the typed stop category and available platform status while replacing arbitrary exception text with a safe message. If the host cannot admit this control, it closes admission and fails the owner rather than leaving a subscription apparently live. Cleanup remains owned and retryable. When a cancelled Android enable later succeeds at the peer, its physical claim remains fenced until an asynchronous CCCD disable succeeds or the GATT generation closes; a replacement cannot take that claim while cleanup remains pending.

The legacy Native Protocol v2 ABI 8 carries scoped notification loss and source termination events, and the requested delivery constraint separately from the selected CCCD mode. Pending and active subscriptions use the same correlated events, including sanitized typed stop categories and available Android status. These mechanisms describe native and deterministic behavior; they are not physical-radio qualification.

## Delivery modes

`deliveryMode` accepts `prefer-notification`, `prefer-indication`,
`require-notification` and `require-indication`.

- **Every platform (legacy rule).** A `require-*` whose characteristic lacks
  the property bit fails `gatt.property-not-supported` before any effect.
- **Android.** `require-*` is sent to the radio (`requested`). The radio writes
  that CCCD mode or refuses before any effect. `prefer-*` is a soft preference
  (`preferred`). `delivery` is the mode the radio actually wrote.
- **Apple.** CoreBluetooth picks the mode and never reports it, so the
  requirement is decided in Rust and is not sent to the radio; `delivery` is
  `unknown` (fix-plan decision 3). Decision C (owner decision pending; one
  policy point, `unenforceable_requirement` in `crates/ubm-mobile/src/session.rs`):
  `require-indication` on a characteristic that can both notify and indicate
  fails `capability.limited` (`gatt.subscribe.delivery`) before any effect,
  because CoreBluetooth enables notifications there. On an indicate-only
  characteristic it stands.

## Counters

`counters`/`native` describe the resources the asking session holds: its lease
namespace on the shared owner. Each manager therefore reports its own
resources and returns to baseline on its own, as the legacy per-manager
counters did (PR210-53). The whole owner is reported separately, under
`process`.

| key                       | session (`counters`)                                        | process (`process.counters`)                                        |
| ------------------------- | ----------------------------------------------------------- | ------------------------------------------------------------------- |
| `activeScanControllers`   | 1 while the session holds a scan membership                 | core scan owned (0/1)                                               |
| `scanConsumers`           | the session's scan membership (0/1)                         | scan members                                                        |
| `chooserSessions`         | 0 (no chooser on mobile)                                    | 0                                                                   |
| `connectionLeases`        | the session's leases                                        | every session's leases                                              |
| `physicalLinks`           | leased peers the core reports connected                     | core live connections                                               |
| `databaseSnapshots`       | leased peers with a current database                        | core connections with a current database                            |
| `physicalCccdEnablements` | distinct characteristic instances the session subscribes    | routed per-instance subscriptions                                   |
| `subscriptionConsumers`   | the session's consumers                                     | core live consumers                                                 |
| `queuedOperations`        | the session's live ops with no platform request outstanding | core queued ops                                                     |
| `dispatchedOperations`    | the session's live ops with a platform request outstanding  | core dispatched ops                                                 |
| `retainedByteBuffers`     | the session's queued data records                           | every session's queued data records + queued central advertisements |
| `restorationRecords`      | restored peers this session claimed                         | restored peers the owner holds                                      |
| `orphanedIpcOwners`       | 0 (no IPC)                                                  | 0                                                                   |

`counters.describe` never counts itself.

- `native`: the session's `pendingRadioRequests` (platform requests its ops
  have outstanding) and `liveOps`.
- `process.native`: `nativeGattAdmissions` counts native FIFO positions,
  including workers waiting to start; `acquiredGattTransports` and
  `pendingGattAcquisitions` count owned acquired transports and pending
  native acquisition answers. Mobile radios currently report zero for the
  two acquired-FD fields. These are process-wide native counts, independent
  of JavaScript wrappers. The remaining fields are `pendingRadioRequests`,
  `lateRadioCompletions` (which
  also counts completions with the wrong shape), `ingressDrops` per class,
  and `liveOps`. Late completions and ingress drops are radio facts that no
  single session owns.
- `connectSections`: live entries of the per-peer connect-section table
  (never removed; a soak can prove no growth from garbage peer ids).

A disposed session still answers `counters.describe`. After a clean dispose it
reports nothing held.

## Platform radio interface

The full shapes are in `crates/ubm-mobile/src/radio.rs`,
`android/src/main/java/com/ubm/core/MobileCoreBridge.java` and
`bindings/uniffi/src/ubm_echo.udl`.

**Ordered-open admission owner negotiation (private, version 3)**

At installation JNI and UniFFI require version 3 of the
ordered-open admission owner identity. Version 3 attests that the adapter and
binding carry typed late failures and unknown omission evidence; the slot
identity and operations retain their version 2 format. Versions 1 and 2 are
refused at installation in either direction, before a radio request. The response is a canonical lowercase
version-4 UUID minted once by the actual Android ordered-group port or Apple
ordered-group bridge that owns admission receipts. Empty, malformed, or
unsupported responses fail installation; Rust stores the validated identity on
`MobileHost`. A different adapter over the same owner must return the same
identity; a replacement owner mints a fresh random UUID. UUID collision
resistance is probabilistic, not a durable cross-process uniqueness ledger.
The Rust `PlatformRadio` seam may report no identity for non-production test
radios; that does not negotiate admission slots.

The identity alone neither fences old work nor proves native teardown. The old
owner and its recovery/cleanup ownership must remain reachable until all its
submissions and effects are resolved, or native teardown proves they cannot
survive. If that proof is unavailable, the bindings retain and report the
unresolved host.

Source contains a separate, experimental owner-retirement protocol version 4.
Its intended distinct canonical UUID prevents a slot-retirement receipt from
being confused with complete host retirement, and its intended coordinator
would close owner admission and join relevant native obligations before
reporting `quiescent`. It is not advertised by `ubm-mobile-wire/3`, is not in a
released Android artifact, and has not qualified Android owner quiescence. It
therefore supplies neither a production capability nor a release claim. The
only current contract is the v3 behavior above: absent an exact released proof,
the host retains the unresolved owner and reports `release-failed`.

**Requests and their expected completions**

- `AdapterState` → `Adapter`
- `StartScan{serviceUuids,deviceAddresses,android{mode,callbackType,legacy}}` → `Unit`
- `StopScan` → `Unit`
- `Connect{peerId,autoConnect,preferredPhy}` → `Unit`. `preferredPhy`
  (Android) is the set of PHYs to establish the link on; a radio that
  cannot do that answers `Failed{unsupported, dispatched:false}` and never
  connects without them.
- `Disconnect` → `Unit`
- `Discover` → `Discovered`
- `Read` → `Bytes`
- `Write{value,withResponse}` → `Unit`
- `ReadDescriptor` → `Bytes`
- `WriteDescriptor` → `Unit`
- `EnableNotifications{epoch,requested,preferred}` → `NotifyEnabled(delivery written)`
- `DisableNotifications` → `Unit`
- The in-progress native ordered-source interface defines `OrderedOpen`,
  `OrderedRegister`, `OrderedRetire`, `OrderedBarrier`, `OrderedDrain`,
  `OrderedAcknowledgeBatch`, `OrderedClose`, `OrderedRetainClaim`,
  `OrderedConfirmCleanup`, `OrderedRemove` and `OrderedForgetRemovalReceipt`.
  A drain returns a bounded batch
  with an ID, replayed until the host acknowledges that exact ID after
  processing its records and fences. Source-failed terminals retain any available
  classified platform failure and actual status through the public ordered poll;
  Android replaces arbitrary exception text with a safe description and does
  not invent a native code when the platform supplied none. An empty drain has no batch ID. Requests
  for a non-retiring barrier place a control in the source FIFO; the host
  reports its fence only after admitting and acknowledging that control.
  after open and source wakes include the tagged source generation and group
  ID; source ordinals and IDs stay u64 at the native boundary. Removal receipts
  stay owned until the host has observed removal and
  definitively forgotten the exact tagged receipt; group IDs are not reused
  during the host lifetime. The `gatt.ordered.*` v3 operation family exposes
  the collection only through the JavaScript host orchestration: its nested
  ordered-group protocol is negotiated as version 2, and the host must retain,
  poll, acknowledge, and close the exact collection. Platform adapter
  operations alone are not a public collection API.
- `ReadMtu` → `Mtu(n|none)`. On Apple this is `none`: CoreBluetooth does not expose the negotiated ATT MTU, and `maximumWriteValueLength` can include a long write.
- `ReadWriteLimits` → `WriteLimits{withResponse,withoutResponse}`: the
  largest single write the OS accepts per mode, both positive. It bounds
  every `gatt.write`/`gatt.write-when-ready`/`gatt.write-descriptor` (`bytes.too-large`,
  `not-dispatched`, above it; a failed read fails the write
  `capability.unavailable` before dispatch). Android answers with-response
  512 (the ATT maximum attribute value; the stack performs the long write)
  and without-response one ATT payload of the MTU `onMtuChanged` reported,
  or of the ATT default MTU 23 before any exchange. Apple answers
  `maximumWriteValueLength(for:)` per type. `connection.maximum-write-length`
  reports the same answer. Android's with-response 512 rests on AOSP: the
  stack sends a prepared write when a value exceeds one ATT payload
  (`system/stack/gatt/gatt_cl.cc` `gatt_act_write`), and
  `BluetoothGatt.writeCharacteristic` throws for a value over
  `GATT_MAX_ATTR_LEN` (512) from API 33; the ATT specification caps any
  attribute value at 512 octets (Core Spec Vol 3 Part F §3.2.9).
- `RequestMtu` → `Mtu(n)`
- `ReadRssi` → `Rssi`
- `RequestConnectionPriority` → `Accepted`
- `ReadPhy` → `Phy`
- `RequestPhy` → `PhyRequest{accepted,observation}`
- `SecurityState` → `Security`
- `CreateBond` → `Security`
- `CancelBond` → `Unit`
- `BondedPeers` → `BondedPeers`
- `AcquireBackground` → `Lease`
- `ReleaseBackground` → `Unit`
- `UpdateBackgroundNotification` → `Unit`
- `AssociateCompanion` → `Companion`
- `Close` → `Closed([scope failures])`

Any request may instead be answered with
`Failed{kind,gattStatus,nativeDomain,nativeCode,detail,dispatched}`
(`nativeDomain`/`nativeCode`: the Apple `NSError` domain and code; absent on
Android, where the GATT status is the identity). Android may also name the
failure (`nativeCompleteFailure(…, nativeCode)`, finding 133): a
foreground-service code such as `foregroundServiceNotConfigured` or a
companion-chooser code such as `associationCancelled`. That name becomes the
failure's `platform.code` for any `kind`, and the Expo layer maps it to
legacy Expo's codes. An operation pending when the Android link goes down
(peer or app disconnect, failed connect, close timeout, reconnect) is
answered `not-connected` with the disconnect's GATT status and
`dispatched:false` for work still queued (finding 132), so it reports
`connection.lost` as legacy's dispatcher did. Service discovery is one of
those operations: the Android driver hands its failure through
(`OwnedAndroidGattRadio.discover` answers a `Result`), so a link that drops
while discovery is pending is `connection.lost`, not
`platform.failure: gatt.discover`. An adapter loss, a database
change and destroy keep `platform`. `dispatched:false` means the
platform refused before sending anything to the peer. `kind` is one of
(contract code in parentheses where fixed):

- `not-connected` (`connection.lost` on both platforms, with the platform's
  answer kept; 5.0 — legacy Apple, and finding 132, reported
  `platform.failure`)
- `peer-unknown` (`peer.not-found`)
- `path-stale` (`gatt.stale-handle`)
- `busy`
- `permission-denied` (`permission.denied`)
- `permission-restricted` (`permission.restricted`)
- `permission-not-determined` (`permission.not-determined`)
- `adapter-off` (`adapter.powered-off`)
- `adapter-unavailable` (`adapter.unavailable`)
- `adapter-resetting` (`adapter.resetting`)
- `gatt-status`
- `cancelled` (`operation.aborted`)
- `unsupported` (`capability.unsupported`)
- `platform`

`busy`, `gatt-status` and `platform` are `platform.failure` with the
platform's own identity (see [Envelope and codec](#envelope-and-codec)),
except Android GATT status 19 (`connection.lost`) and the Apple owned
radio's read/notify refusals.

An Apple operation pending at a disconnect (the owned radio's 1016 or 1020,
CoreBluetooth `peripheralDisconnected` 7) is `not-connected`, so it reports
`connection.lost` like Android, with the `NSError` domain and code as
`platform` (owner decision, 5.0: every platform reports one word for one
fact; this supersedes finding 132's Apple identity rule).

Rust maps the kind to the contract identity once, per request kind.

**Ingress**

- `Advertisement`
- `Connection{peerId,connected,status}`: `status` is the platform's reason
  for a disconnect (Android GATT status; the CoreBluetooth disconnect
  `NSError` code, `null` when it gave none). A disconnect with a non-zero
  status ended for a reason other than this app's release, so it is a link
  loss (`link` reason `peer`) even while a release is pending; a clean
  disconnect (status 0 or `null`) confirms a pending release (`local`).
- `ServicesChanged`
- `Notification{instance,epoch,value}`: stamp the value with the epoch from
  the enable.
- `AdapterState`
- `ScanFailed`
- `SecurityChanged`
- `Restored{peers}`
- `Dropped{class,detail}`: use this for a platform fact the adapter cannot
  translate, such as a manufacturer section shorter than 2 bytes.

The host refuses and counts malformed advertisements:

- an RSSI or TX power outside i8;
- a non-UUID service;
- an empty peer id.

The advertisement also carries `connectable`, the solicited and overflow
service UUID lists, and (Android) `appearance` and the raw record bytes.
"Not reported" is `None`. Over JNI, `connectable` is `-1` for unknown,
`appearance` is `ABSENT_INT`, and a UUID array or the raw record is `null`
when not reported. UniFFI carries neither `appearance` nor the raw record:
CoreBluetooth reports neither.

**JNI (`MobileCoreBridge`).**

- **Host lifecycle.**
  - `nativeInstallHost(RadioHost, WakeListener, platform, owner, adapterLabel)`
    installs the process host.
  - `nativeShutdownHost()` returns the cleanup JSON.
  - `nativeHostInstalled()`.
- **Sessions.**
  - `nativeOpenSession(owner, expectedWireRevision, backgroundScope)` returns
    `{sessionId,contractRevision,wireRevision,buildIdentity}`. A foreign wire
    revision fails `protocol.incompatible` before any session exists.
    `backgroundScope` (non-empty) is the module instance whose background
    leases the session shares.
  - `nativeReleaseBackgroundScope(backgroundScope)` returns the cleanup JSON
    after releasing every background lease of the scope.
  - `nativeInvoke(sessionId, op, argsJson, InvokeCallback)` is asynchronous.
  - `nativeDrain(sessionId, maxItems, maxBytes)`.
- **Answers and facts.** Typed `nativeComplete*` and `nativeIngest*` calls
  return a status:
  - `0` delivered or accepted;
  - `1`, `2`, `3` late or mismatched completion, or a dropped ingress class;
  - `4` closed;
  - `-1` no host.
- **Build identity.**
  - `nativeBuildIdentityJson()` returns the `ubm-native-build-identity/1`
    record emitted by `bindings/jni/build.rs`.
  - `nativeContractRevision()` returns the core's `CONTRACT_REVISION`.
  - `nativeWireRevision()`.
- **Discovery encoding.** `nativeCompleteDiscovered` takes a pre-order tree:
  - levels 0/1/2/3 for service, characteristic, descriptor and inclusion target;
  - service metadata bits and Android `PROPERTY_*` characteristic bits as
    described above; inclusion rows retain target service occurrence identity.

**Native continuation ownership.** JNI and UniFFI expose a process-owned
continuation executor independently of React Native module sessions. Platform
adapters serialize declarations and route native wake facts; the shared Rust
owner performs connect/discover/resubscribe, recovery and handoff. Native-only
sessions use no JavaScript wake sink, so notification intake does not create
orphan renderer wake records.

The `continuation_execute`, `continuation_describe_backlog`,
`continuation_prepare_claim` and `continuation_acknowledge_claim` methods return
the standard success/failure envelope. JNI uses their `nativeContinuation*`
counterparts. Untagged JNI continuation calls require the legacy host; they
reject when a binding-scoped host is retained instead of selecting another
host implicitly. Untagged recording control likewise rejects in that case,
while an explicit host-independent recording route accesses the shared journal
registry without selecting a host. Android JNI also
exposes exact-binding continuation, ordered-recording and session receipt
controls; an unknown or retired binding is rejected. Its explicit retained
claim v1 prepare, acknowledgement and receipt retirement entrypoints coexist
with the legacy claim protocol and are declared in the TurboModule schema.
The Android production factory uses the binding-aware port for radio callbacks,
host ownership and session controls. Because the registry cannot yet identify
the owner of a legacy recording across hosts, Android refuses a journal stop
when another host or an installation is retained. Offline stop requires no
retained host; a bound stop requires that binding to be the sole retained host.
The refusal is retryable after ownership is resolved. Apple has not implemented
the retained-claim v1 module methods and its React Native binding does not
advertise them.
The prepared token pins one prefix until explicit application
acknowledgement; a receipt may require another prepare/ACK cycle for an unread
or cleanup-generated tail. A lost ACK reply is retried using the same token.
Failed release retains ownership, and the sealed outbox reports subsequent
intake through cutoff loss counters. No native release is authorized by an
unvalidated JavaScript payload. `continuationOutcome` is the latest recovery
attempt, distinct from the platform's persisted original wake result.

Declaration replacement uses `continuation_reserve_declaration` → platform
persistence → `continuation_commit_declaration`, with cancellation on persistence
failure. `continuation_seed_declaration` establishes cold-start authority from
the persisted order. A captured old wake cannot execute after a newer declaration
commits, and execution cannot pass a pending reservation. These synchronous
admission operations do not wait for radio I/O. The platform store's process
visibility is not a disk-fsync guarantee.

The public operation and bounded-memory limitations are documented in
[`BACKGROUND.md`](BACKGROUND.md); these bindings do not imply OS relaunch,
durable recording, or physical-device qualification on another host.

**UniFFI.**

- Namespace functions:
  - `mobile_host_install(radio, wake, platform, owner, adapter_label)` throws;
  - `mobile_host_current()`;
  - `mobile_build_identity_json()`;
  - `mobile_contract_revision()`;
  - `mobile_wire_revision()`.
- `MobileCoreHost.{complete, ingest, open_session, shutdown}`.
- `MobileCoreSession.{session_id, admission_json, invoke, drain}`.
- Callback interfaces: `MobilePlatformRadio`, `MobileWakeSink`,
  `MobileInvokeCompletion`.
- The generated Swift, Kotlin and Python in `bindings/uniffi/generated/` are
  regenerated with the pinned `uniffi-bindgen 0.32.1`
  (`bindings/uniffi/run_uniffi_roundtrip.sh`).

## Golden vectors

- **Source.** `crates/ubm-mobile/golden/wire-vectors.json` is envelope and
  drain text produced by the owner over the scripted radio
  (`crates/ubm-mobile/tests/golden.rs`). Clock fields are normalized to 0.
- **Check.** `cargo test -p ubm-mobile` fails when the file drifts.
- **Regenerate.**
  `UBM_MOBILE_GOLDEN_WRITE=1 cargo test -p ubm-mobile --test golden`.
- **Replay.** `__tests__/backends/reactnative/rust-core-wire.golden.test.js`
  runs every vector through the TS parsers with `Buffer`/`atob` removed.
  - It requires every TS op to be covered.
  - It checks the bytes exactly.

## Core facts read

`crates/ubm-mobile/src/compat.rs` is the one place that reads:

- `PeerRecord::database_generation`;
- `LifecycleEvent::database_generation`, read before the transition;
- `CentralResourceCounters::{queued_operations, dispatched_operations}`.

A transition that arrives without a generation still surfaces, as
`ingress-drop{class:"control"}`. It is never given an invented generation.

## Evidence level

Evidence level: deterministic only. That covers:

- the scripted-radio Rust tests;
- the JVM JNI exchange (`bindings/jni/run_mobile_roundtrip.sh`);
- the UniFFI unit exchange;
- the golden replay.

None of this is physical-radio proof. The Polar H10 rows need the ANDROID and
APPLE adapters on devices.

### Android subrate request admission

The native runtime probe requires SDK 36.1 and the public integer-returning
`BluetoothGatt.requestSubrateMode`. It runs before the backend registers
`connection:subrate`; a major API level supplied by JavaScript cannot enable it.
The presets map `default` to BALANCED, `low-latency` to OFF, `low-power` to LOW
and `high-throughput` to HIGH. SYSTEM_UPDATE and NOT_UPDATED are not requests.
Reflection accesses this public API while retaining the package's compile-SDK
36.0 floor; an older Boolean preview is rejected. Probe errors other than a
missing method fail host admission rather than silently disabling the feature.

The operation uses the native connection queue, cancellation and deadline.
The app supplies BLUETOOTH_CONNECT and either companion association or
BLUETOOTH_PRIVILEGED; UBM does not obtain them or escalate privilege. An OS
refusal retains its BluetoothStatusCodes name and numeric value under
`platform.metadata.androidBluetoothStatus`, with its native domain, never
`androidGattStatus`. SUCCESS means the stack accepted the request. It provides
no measured factor, so the public result's observation remains null. A failed
request does not destroy the connection or fabricate an outcome.

See [Android BluetoothGatt](<https://developer.android.com/reference/android/bluetooth/BluetoothGatt#requestSubrateMode(int)>)
and [BluetoothStatusCodes](https://developer.android.com/reference/android/bluetooth/BluetoothStatusCodes).
Physical SDK 36.1 qualification remains pending; controlled native and bridge
fixtures do not establish peer negotiation or radio interoperability.

### Android encryption observations

The bond receiver also owns `ACTION_ENCRYPTION_CHANGE` on API 36+. Only LE
transport feeds LE security state. A successful broadcast reports its own
`EXTRA_ENCRYPTION_ENABLED` answer, without a second snapshot replacing it.
The peer broadcast carries no GATT generation. Its reported answer remains an
event observation, but is never cached as the current link's snapshot: a delayed
broadcast from an old link must not populate its replacement. Event-only API 36
state queries therefore report unknown.
SDK 36.1 adds `getEncryptionStatus(TRANSPORT_LE)` through the public API lookup.
A null snapshot means unencrypted **or disconnected**, and remains unknown;
a separate connection-status query cannot disambiguate it atomically. A non-null
snapshot reports its own encryption algorithm, and a locally managed generation
change during the getter prevents publication as a current-link fact. API 35
reports encryption unsupported.

Encryption does not establish authentication or Secure Connections. Their
unsupported fields remain explicit until an independent platform mechanism
can answer them. The app supplies BLUETOOTH_CONNECT; UBM never substitutes a
permission failure with an unencrypted value.

`security-failed {peerId,error}` is a typed drain record. An attributable
failure names its peer; an unattributable source failure uses `peerId: null`
and terminates all security watches. HCI Encryption Change status is retained
as `platform.metadata.androidEncryptionStatus`, independently of ATT/GATT
status. `session.reconcile.securityFailures` retains the same source errors
if the bounded control queue loses their records. Late opening snapshots
cannot resurrect terminal watches or replace newer events. Successful fresh
observations recover the peer source. A new `security.state` or new watch also
admits an explicit fresh probe after a transient source error; it need not wait
for another bond or encryption event. Its successful answer clears only failures
already present at admission. A newer peer/global failure still wins, and an
unsuccessful probe reports its current native error. Existing terminal watches
remain terminal. Rust reconciliation retires the same old failure on successful
fresh observation. A destroyed owner still refuses admission. Callback ownership retires immediately
on receiver release even while OS unregister debt remains retryable.

The native receiver/callback fixtures simulate runtime floors and OS answers.
They do not establish physical API 36/36.1 radio qualification. See
[BluetoothDevice](https://developer.android.com/reference/android/bluetooth/BluetoothDevice)
and [EncryptionStatus](https://developer.android.com/reference/android/bluetooth/EncryptionStatus).

### Native GATT readiness admission

`gatt.write-when-ready` is one native operation. Its owned payload and bounded
per-peer FIFO slot are acquired when the mobile session admits the request,
before its asynchronous worker starts. The original budget includes queue time
and waiting for CoreBluetooth readiness. Native service-change and link-end
signals interrupt the wait without requiring a later readiness edge. A request
from an invalidated queue admission cannot adopt a later discovered database.
Cancellation removes exactly that operation's slot; later callers retain their
order. Android refuses this operation because it has no corresponding readiness
signal. The RN manager does not schedule a second TypeScript readiness queue.

`peers.connected` is a read-only native request with
`{operationId, services: [UUID], budgetMs?}` and returns `[peer record]`.
Apple requires at least one canonical service UUID; Android requires an empty
list. The platform radio answers `ConnectedPeers` independently of Rust's owner
cache. The result creates no connection lease or cached owner record. Cancellation,
the original deadline, and session disposal fence publication of late results.

`peers.resolve` now carries `{reference, operationId, budgetMs?}`. An app-held
identifier absent from the owner cache is resolved through the native identifier
lookup: Apple `retrievePeripherals(withIdentifiers:)`, Android validates the
canonical device address and obtains an OS device handle, using current system
GATT/bond inventory first for its cached name. A native miss returns null. This
route adds no owner peer,
connection lease or advertisement evidence; a native identifier match reports
unknown connection/reachability unless another independently retained observation
establishes those facts. System-connected mobile results use origin references
that can round-trip through this lookup independently of the bonded category.

The rc.21 remediation advances the private wire from revision 1 to revision 2.
Required native FIFO/acquired-resource counters, observed nullable service
metadata and the new owned operations are negotiated on both sides. A
revision-1 binary or client is rejected before opening a session; legacy
recording and platform receipts keep their original wire identity.

### Recorded ordinary subscriptions

`gatt.subscribe-recorded` uses the ordinary peer, selector, consumer, operation,
and delivery fields plus `recording: { id, maxBytes, maxRecords }`. The owner
commits generation and selector registration before enabling notifications and
routes that consumer's values to its peer-bound journal. Other consumers retain
their ordinary outbox routes. Values are available through bounded recording
prepare and explicit acknowledgement, including after a process restart; they are
not delivered in the recorded consumer's ordinary stream. Native receipt fields
are retained when present. Queue admission alone is not durable acceptance.

After a journal commit, the host coalesces payload-free `recording-changed`
controls by consumer and recording ID through the existing session wake path.
These bounded hints can overflow or end; they carry neither values nor ACK
rights. Append/status failures also emit hints, including failures whose status
could not be persisted; a hint does not establish storage success. Callers
perform an initial prepare/status check and repeat on hints or
overflow. After confirmed removal, they must prepare until drained and check
status again even if the hint stream ended before cleanup committed its final
tail. Recording status remains the authority for collection failure.

The standalone React Native recording controller also exposes a payload-free
`onRecoveryHint` observer. Successful native unsubscribe or session cleanup
notifies active module observers, including cleanup completed by a retained
retry. Failed cleanup does not notify. This is a request to recheck recording
status and data, not a persistence receipt or proof all owners are quiescent.
Install the observer before the initial recovery pass and repeat a pass when a
hint arrives during it. Observer installation does not open or close a session
or install Bluetooth; delivery is not an OS wake guarantee.

### Apple notification-failure spool

`notificationFailureSpoolConfigure(recordingId, maxBytes, maxRecords)` is an explicit Apple-only
durability attachment for an **already existing, host-owned** ordered recording.
It accepts an opaque recording ID, never a path, plus decimal `u64` bounds for
the separate sidecar; it returns versioned JSON with `status: "configured"`
and the accepted independent quota, or an explicit closed/error status; other
hosts report `unsupported`. Once
configured, an Apple source-failure callback that cannot use its bounded
in-memory receipt is durably appended with an adapter-monotonic sequence.
On a later enable the adapter resumes from the spool's nondecreasing source
watermark, drains the exact FIFO page only after older in-memory receipts, and
acknowledges a row only after V1 source ingress reports `accepted`. A lost
acknowledgement remains replayable with the same source identity and failure;
configuration, a successful append, or a wake hint is not itself downstream
acceptance.

### Ordered terminal failure summary

Shared ordered terminal and recording wire records use `failureSummaryVersion: 1`
alongside `secondaryFailure`, `additionalFailureCount`,
`failureCountOverflowed`, and `failureObservationsOmitted`. The first field
retains one typed later failure. The decimal count includes separately observed
failures after that first one; it is exact unless the counter-overflow flag is
true. The omitted flag says native overflow may have hidden an unknown number;
that number is never added to the observed count. Legacy records without flags
leave these answers unknown. The summary is folded into the final terminal
before publication and retained in terminal discard evidence.

The zero-member failed-setup source retains its bounded control prefix separately
from the terminal and summarizes later failures and overflow before publication.
Exact late overflow rejection evidence uses the terminal's available rejection
fields; conflicting evidence is refused and remains unacknowledged. If the
preterminal control queue fills, the native batch likewise remains unacknowledged
and can prevent final drain. Android transports typed subsequent failures and unknown omission records
through JNI into the shared summary. Apple retains later failure observations
until sealing and transports them through UniFFI, with a separate unknown
omission marker when its bounded failure queue fills. The mobile ordered-group
protocol nested inside `ubm-mobile-wire/3` requires version 2; the desktop native binding requires group version 5
and recording-reclaim version 2, and
Electron/Tauri IPC negotiates versions 6 through 10. Ordered routes require a
selected version of at least 9; a lower selected version is refused before an
ordered source opens. Historical recording rows without these fields remain
readable and retain their original bytes. Native artifact rebuilds and the
cross-host runtime qualification remain separate release steps.

## Native consumer control v1

This separate trusted session method is absent from the React Native
operation table. Use an [application-owned session](BACKGROUND.md#application-owned-native-sessions)
and the usual success/error envelopes. Send
`{"version":1,"action":"capabilities"}` to check `ordered` before admission.
Connect and discover using the same session. Substitute actual peer, connection
and database identities in this example.

```json
{
  "version": 1,
  "action": "reserve",
  "key": "1",
  "maxItems": 32,
  "maxBytes": 16384,
  "maxAgeMs": 100,
  "declaration": {
    "kind": "ordered-recording",
    "version": 1,
    "peerId": "device",
    "connectionGeneration": "1",
    "databaseGeneration": "1",
    "maxItems": 256,
    "maxBytes": 65536,
    "maxControls": 16,
    "members": [
      {
        "memberId": "0",
        "publicMemberId": "measurement",
        "delivery": null,
        "preference": null,
        "selector": {
          "serviceUuid": "180D",
          "serviceOccurrence": "0",
          "characteristicUuid": "2A37",
          "characteristicOccurrence": "0"
        }
      }
    ]
  }
}
```

Use strictly increasing positive decimal keys within a session. Reserve
returns `collectionId`. Repeat the identical request to recover a lost reply.
The declaration sizes the queues. Outer limits size the prepared batch,
with bytes measured before JSON encoding. Choose realistic limits for the
native reader. Each subsequent request includes version, key and action.

- `open` accepts optional `budgetMs`. Keep the owner through failed opens.
- `prepare` waits up to the batch age. Issue one at a time. A null result
  means no batch is ready. Otherwise retain `batchId`, `payloadBytes`,
  `gapBefore` (decimal counts of values, bytes and controls) and `deliveries`
  in order. Each delivery contains `deliveryId` and an ordered revision 2
  `record`, including the original native receipt when available. The private
  mobile transport uses padded `bytesB64` for the value payload.
  If the success envelope exceeds 1 MiB, the response contains `batchId`,
  `offset`, `totalBytes` and `chunkB64`. Repeat `prepare` with that batch ID
  and the next decoded byte offset. Concatenate the decoded slices before
  parsing the UTF-8 success envelope. Only acknowledge the full batch.
- `ack` takes the exact decimal `batchId` and `progress` of `delivered` or
  `durable`. Retry the same acknowledgement on a lost reply.
- `status` reports source generation, accepted, delivered, durable, dropped
  values, bytes and controls, tail uncertainty, terminal, stopping and released.
  The [counter definitions](UNIFIED_SEMANTICS.md#trusted-native-notification-consumers)
  distinguish transfer from a host-confirmed storage barrier.
- If source admission reports `gatt.ordered.ingress.record-too-large`,
  `increase-capacity` with a larger `maxBytes` retries the retained source
  record. This grows ingress only. The transfer queue and batch limits stay
  fixed. An unrepresentable record still requires explicit error handling.
- `stop` accepts optional `budgetMs`. Continue preparing and acknowledging
  on `pending-drain`. Allow physical cleanup to settle on `pending-source`.
  Retry until `released`, then `forget` the key before closing the session.
