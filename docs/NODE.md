<!-- docs/NODE.md -->

# Node.js

The root import does not open an adapter. Pick the entrypoint for your OS:

| Import                                   | Host    | Radio underneath                    |
| ---------------------------------------- | ------- | ----------------------------------- |
| `unified-ble-manager/node/corebluetooth` | macOS   | shared Rust core over CoreBluetooth |
| `unified-ble-manager/node/winrt`         | Windows | shared Rust core over WinRT         |
| `unified-ble-manager/node/bluez`         | Linux   | shared Rust core over BlueZ         |

All three execute one shared Rust core (`DesktopCentral` in `crates/ubm-desktop`, btleplug plus narrow OS adapters) through one N-API addon. This source targets `5.3.0`. Verify publication in the npm registry. Tagged releases ship the addon prebuilt for `linux-x64`, `linux-arm64`, `darwin-arm64`, `win32-x64` and `win32-arm64`, under `native/desktop-core/prebuilds/<platform>-<arch>/`. A normal install compiles nothing and needs no Rust toolchain. The app no longer needs `dbus-next` on Linux. Bun 1.4.2 loads that same addon: `bun scripts/ci/bun-desktop-host-smoke.js` opens the synthetic central and closes it, and `--list-adapters` lists the OS adapters. On glibc Linux x64 that listing returned both host adapters. `scripts/ci/bun-desktop-h10-session.js` is an opt-in session for a simulator named exactly `SIM Polar H10 0001`. On macOS Apple Silicon, Bun 1.4.2 scanned, connected, read, wrote, notified, and disconnected through CoreBluetooth. On glibc Linux x64 the same GATT session completed over BlueZ and `setEventWaker` ran. Against the installed `5.87-ubm.4` daemon, disconnect after discovery returned `lease-released-protected` and left the link up, which Node does on that stack as well. Source `5.87-ubm.6` ends a finished read or write hold when the call completes. That daemon was installed and the same H10 session then returned `lease-released-indeterminate` and left the link up, because profile-probe auto-connect bookkeeping was recorded as an unknown holder. Source `5.87-ubm.7` does not treat that bookkeeping as a hold on an exclusive link this process created, and that exclusive release stops kernel auto-connect for an untrusted device. Installing it changed the same H10 disconnect to `lease-released-protected` and left the link up: the controller had already initiated the bonded link, and the lease adopted it as borrowed. Source `5.87-ubm.8` releases a locally initiated link when no other application hold remains. Installing it, the same H10 session reported disconnect `released` and close `released`, and the link was down. Bun is not a separate radio backend, and this does not change a platform evidence label.

macOS desktop support is Apple Silicon (`arm64`) only. Windows and Linux desktop support includes `arm64` and `x64`.
Intel macOS desktop is outside the UBM support policy; this is a package policy,
not a claim that Apple no longer supports every Intel macOS version. It does not
provide an Intel desktop source-build support path. iOS/tvOS simulators are `arm64` only;
physical iPhone support is unchanged. The simulator policy requires an Apple Silicon Mac,
not an Intel simulator or a Rosetta workaround.

Runtime requirements:

- **Linux:** glibc 2.35 or newer, and `libdbus-1.so.3` (package `libdbus-1-3`). musl is not supported: loading fails with `no-prebuilt-for-target`, and the detected libc is in the error. A `dlopen` failure, such as a missing `libdbus`, is reported verbatim.
- **macOS:** the process must hold Bluetooth permission (TCC). A process without it is terminated by macOS when the radio opens. That is a macOS policy, not a library failure.
- **Windows:** Windows 10 1809 or newer with a Bluetooth LE adapter.

## One-call factories

```ts
import { createCoreBluetoothBleManager } from 'unified-ble-manager/node/corebluetooth'
import { createWinRtBleManager } from 'unified-ble-manager/node/winrt'
import { createBluezBleManager } from 'unified-ble-manager/node/bluez'

const manager = await createCoreBluetoothBleManager()
```

Backend and adapter ids are the 4.x ones: backend ids `unified-ble:corebluetooth`, `unified-ble:winrt` and `unified-ble:bluez-dbus` (`COREBLUETOOTH_BACKEND_ID`, `WINRT_BACKEND_ID`, `BLUEZ_BACKEND_ID`), and adapter ids `corebluetooth-default-adapter`, the BlueZ object path (`/org/bluez/hci0`) and the raw Windows adapter device id. An adapter id depends only on that adapter, so a persisted `adapterId` keeps working when other adapters come and go.

If there is no adapter, the factory throws `adapter.unavailable`. If more than one adapter exists and you omit `adapterId`, the factory picks the first one in a deterministic order (by adapter id), so a single-adapter host needs no configuration and a multi-adapter host selects the same controller every run. `provider.listAdapters()` lists every OS adapter. An adapter the OS could not describe is still listed, as `unavailable` with the OS's reason. Pass `adapterId` to target a specific controller.

On `SIGINT`/`SIGTERM`, await `manager.destroy()`. Then scan/connect/GATT with the same `BleManager` helpers as React Native.

### Durable terminal evidence

Terminal evidence is opt-in at both boundaries: `terminalEvidence` bounds the
public canonical record and durable retained capacity; `terminalEvidenceStore`
is a trusted Node/Electron-main-owned native ledger. Provide both to any
one-call Node factory. The directory and decimal `maxBytes` are never
renderer-supplied values and are opened before scan or subscription activation.
If the ledger is absent, a requested terminal-evidence scan or subscription
fails with `capability.unsupported`; the package never silently downgrades it.

Each joined shared-scan lease owns its own reservation scope. Native admission
binds that scope to the live source before the join succeeds. A source terminal
is retained separately for each bound scope; the owner's receipt is never
substituted for a joined lease's receipt. Leaving a joined lease detaches only
its binding and keeps the owner's physical scan active. A captured terminal
retains its evidence and cleanup ownership until its own delivery or recovery
settles.
Successful explicit owner stop also records `owner-released` through the native
authority before delivering that terminal to evidence-enabled leases. A source
terminal captured first keeps its original reason, error and retained bytes.

```ts
const manager = await createCoreBluetoothBleManager({
  terminalEvidence: { maximumCanonicalBytes: 4096, maximumDurableBytes: 1_048_576 },
  terminalEvidenceStore: { directory: '/var/lib/my-app/ubm-terminal-evidence', maxBytes: '1048576' }
})
```

After a process restart, the returned Node manager exposes the same desktop
recovery shape as Electron and Tauri: `list`, non-destructive `read`, then
explicit `acknowledge`. Handles are opaque, local to that manager instance,
and cannot be reused after restart or acknowledgement. The trusted host owner
selects recoverable rows internally; applications never provide a recipient or
producer claim. Keep the same private ledger directory (and, when supplied,
the same `owner`) when reopening it.

```ts
for (const record of await manager.terminalEvidenceRecovery.list()) {
  const value = await manager.terminalEvidenceRecovery.read(record.handle, record.byteLength)
  await persistExactly(value.canonicalBytes, value.digest) // application durability boundary
  await manager.terminalEvidenceRecovery.acknowledge(record.handle)
}
```

Reading never retires a record. Call `acknowledge` only after the exact bytes
and digest have been durably consumed; an interrupted application may list and
read the record again on its next start.

Canonical payloads keep receipt `formatVersion: 1`. A payload containing an
ordinary singleton `$bytes` record also carries root `encodingVersion: 2`:
actual byte values retain their hex tag, while each ordinary singleton
`$bytes` value is wrapped in a one-element array. The marker makes those cases
unambiguous without reserving metadata keys. Unmarked saved payloads retain
their legacy decoding behavior. Hydration validates and preserves optional
error `commit` and `orderedFailure` evidence as well as platform metadata.

For an evidence-bound desktop scan, the host stages the canonical terminal
record before delivering the terminal to JavaScript. A staged record can be
recovered after a restart even if the normal commit has not completed. If
staging fails, the scan reports the source failure and retains any unfinished
cleanup; it does not claim that an unstaged record is recoverable.

Evidence-bound N-API V2 subscriptions also stage ordinary source failures
after their buffered values drain. The provider normalizes the original native
error, commits the matching canonical bytes, and acknowledges the pending
token before delivering the terminal. Its internal terminal operation identity
keeps native staging and provider encoding identical. Unbound failures and the
legacy V1 polling rejection retain their existing behavior.

`list()` remains strict: if another live recovery controller holds a producer
lane, it reports that contention instead of pretending the lane is empty. For
an additive, non-blocking refresh use `listWithStatus()`. It returns the cold
records it could acquire and `busyProducers` (`scan` and/or `subscription`) for
lanes currently held elsewhere; retry that lane after its controller closes.

Each scan consumer retains its own record through terminal delivery. An
owner and a joined consumer can finish independently while a recovery
reader opens another record. A live source reuses its existing file lock
during handoff. Recovery still requires exclusive ownership of that record.

### Load and identity failures

The addon is found only from the installed package's own location: never through the process cwd, never from another platform's or architecture's binary, and never through a TypeScript fallback. Before any radio call, the host checks the binary's `nativeBuildIdentity()` against the identity the package was sealed with: contract revision, source digest, binding schema, target, and release profile.

| Cause                                                               | Error                                                                                       |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| No prebuild for this platform/arch/libc                             | `capability.unavailable` · `<host>.native-boundary.load` · `no-prebuilt-for-target`         |
| The OS refused to load the file                                     | `capability.unavailable` · `<host>.native-boundary.load` · `load-failed` (dlopen text kept) |
| File does not match its identity sidecar, or the sidecar is missing | `protocol.incompatible` · `<host>.native-boundary.version`                                  |
| Binary identity differs from the package                            | `protocol.incompatible` · `<host>.native-boundary.version` (the differing fields are named) |
| `UBM_NAPI_ADDON` is not an absolute path                            | `argument.invalid` · `<host>.native-boundary.load`                                          |
| Factory called on the wrong OS                                      | `capability.unavailable` · `<host>.native-boundary.load` · `{linux,macos,windows}-required` |

`<host>` is the 4.x operation prefix of each OS: `direct-gatt` (CoreBluetooth), `winrt` or `bluez`.

### Scan observations

The core queues reports only while a scan is live and clears the queue when a scan starts or stops, and the provider refuses (with a `scan-observation-foreign` diagnostic) any observation the core queued for another scan. A report is not necessarily a fresh over-air advertisement: scan admission can reobserve known OS device state. Each native observation's `receivedAtMonotonicMs` is when the core received it, on the host's clock, not when the host took it. `provenance` distinguishes `platform-raw`, `platform-derived`, and `core-merged`. The OS's merged device state (BlueZ `Device1`, a known-device report) is `platform-derived`; a single advertisement's own data is `platform-raw` on WinRT and `platform-derived` on CoreBluetooth (a parsed advertisement dictionary) and BlueZ.

Scan ownership is captured at native callback ingress and cleanup fences the
accepted callbacks before a replacement scan takes ownership. This identifies
when the host delivered an observation to UBM; it does not establish when a
radio packet was received. In particular, CoreBluetooth does not provide an
over-the-air scan generation for a callback first delivered after a new scan
has started.

Public scan observations preserve this provenance and the optional exact `origin`:
`advertisement` or `device-state`. The latter may contain the OS's cached service
UUID union, including Classic services; it is not a claim that those UUIDs were
advertised in one BLE packet. Electron and Tauri preserve supplied origin through
IPC. Either metadata field remains absent when the producer does not supply it;
clients must not infer origin from RSSI, platform, or service UUIDs.

### Explicit BlueZ acquired GATT transports

On an eligible Linux characteristic, `characteristic.acquireWrite(options)`
opens the optional native `AcquireWrite` route. Its owned writer exposes
`mtuBytes`, `write(bytes, options)` and asynchronous `close()`. The MTU comes
from that acquisition's reply. A packet must fit `min(mtuBytes - 3, 512)`;
oversize input is refused rather than split. Writes copy the caller's bytes
before waiting, share the connection's native FIFO, and retain the original
deadline through backpressure. Native socket acceptance reports commit state
`unknown`; it does not prove that the peripheral received the value.

`characteristic.acquireNotifications({ stream, ...options })` opens the optional
`AcquireNotify` route. It exposes the acquisition's `mtuBytes`, bounded `values`
and asynchronous `close()`. Each packet owns its bytes. Empty packets remain
values; socket HUP is an explicit transport failure. Delivery kind is `unknown`
when the FD does not identify notification versus indication. Stream policies
account for overflow; closing the stream also closes its acquired resource.

AcquireWrite requires `write-without-response`; AcquireNotify requires notify
or indicate. Optional method/property absence reports `capability.unsupported`,
and an existing acquisition reports the native ownership refusal. These calls
never substitute ordinary writes or CCCD subscriptions. A dedicated D-Bus
sender owns each pending acquisition and returned descriptor, so cancellation
before the FD reply also ends the daemon admission. Failed descriptor or sender
cleanup remains owned for retry. Check the cleanup record returned by `close()`.
If the captured daemon owner changes or disappears while an acquisition is
pending, publication fails with `backend.reset` and the sender and descriptor
are closed. The operation retains the D-Bus failure or observed owner identities;
it never redirects the acquisition to the replacement daemon.

A returned native handle is owned before validating its transport metadata.
Malformed metadata rejects with `protocol.violation`; failed compensating
cleanup is reported alongside that cause and remains owned for connection
release or manager destruction to retry. No usable acquired transport is
published from the malformed response.

Connection lease release closes its acquired descendants. Database changes,
physical link loss, adapter reset and source failure terminalize old sessions;
reconnection requires a new acquisition and native MTU. The optional native
route and its source/control tests do not establish physical-radio evidence.
Linux Node/Bun qualification and retained support labels remain separate.

The same public acquired handles cross Electron's trusted-main IPC route and
the Linux Tauri plugin's native-central route. The renderer receives copied
packets and opaque lease-owned handles; it never receives a descriptor or opens
an addon. Acquired writes retain the native FIFO and original deadline.
Closing a notification iterator closes its native acquisition. Renderer
teardown, database retirement and connection release retain failed child
cleanup for retry. Returning a native handle to a different renderer lease
does not transfer ownership. An ordinary CCCD removal that is still owed blocks
acquired notification admission until that removal succeeds.

The maintained producer ends an acquired notification socket if packet delivery
fails or is truncated, so the stream cannot silently continue after losing a
native value. A notification arriving while the FD acquisition is still waiting
for readiness refuses that pending acquisition explicitly. Values are observed
through the FD only after successful acquisition; applications needing continuous
capture must qualify that acquisition boundary on their actual peripheral.

### System-connected peers on macOS

Linux and Windows expose independent native known/system-connected inventories.
Their capability descriptions do not require saved references or a service
filter. CoreBluetooth's restrictions below apply only to that backend. A native
inventory result describes OS membership and does not acquire a library lease.

A peripheral already connected elsewhere may no longer advertise. Use
`manager.peers.connected({ services: ['180d'], timeoutMs: 10_000 })` to retrieve
matching CoreBluetooth peers, then `manager.connect(peer)` to acquire your own
connection lease. Lookup does not connect, disconnect, or claim ownership. The
service filter is mandatory and uses OR semantics. Persisted application-scoped
references can be resolved without scanning; identifier resolution alone reports
connection state as unknown. See [peer directories](PEERS.md#corebluetooth-desktop-retrieval)
for query limitations, cancellation and the distinction between OS connection
membership and local ownership.

### Error operation ids

Every public error reports the 4.x operation id of its host and operation, as the TypeScript backends did: `direct-gatt.connect`, `winrt.gatt.read`, `bluez.scan.start`, `direct-gatt.gatt.database-read` (a database handle's read on CoreBluetooth and WinRT; BlueZ handles reported `bluez.gatt.read`), `winrt.security.pair`, `bluez.provider.select-adapter`, and so on. The core's own operation for the failure (for example `gatt.read` or `discovery.database-bound`) never becomes the public id. When the error has no OS detail it is kept for diagnosis in `platform.metadata.coreOperation` of the `desktop-rust-core` / `core-detail` detail.

Source mode, for contributors only: `UBM_NAPI_ADDON=/absolute/path/to/ubm_echo.<platform>-<arch>.node` loads that checkout build exclusively (built by `node scripts/ci/build-napi-addon.js`). Digests are still checked. Only the release-profile rule is relaxed.

### BlueZ connection policy, bus and pairing generation

`createBluezBleManager`, `createBluezProcessHost`, `createDbusNextBluezBackendProvider` and Electron main's `createElectronMainBluezBackendProvider` share these trusted host options.

The shared Rust authority resolves and pins the current unique D-Bus owner of
`org.bluez` itself. Applications do not copy daemon owner strings. Optional
`connectionPolicy: { mode: 'le-bearer', daemonUniqueOwner }` restricts construction
to a deliberately supplied owner; it is not an implementation attestation.
An introspection entry alone is not proof: BlueZ can expose an unimplemented
LE interface. The selected adapter must answer the versioned
`LinuxAuthority1.GetContract` lease/GATT handshake `(1,2,1)`. Lease revision 2
includes the actual, exact-generation MGMT disconnect observation in a physical
release answer; older daemon revisions are refused rather than losing that
detail when the release reply precedes the event. The backend checks
the owner pin before connection effects and never substitutes a restarted daemon or generic
device-wide `Device1.Connect`/`Disconnect`. It does not run privileged commands,
modify daemon configuration, or add a compatibility fallback.

The native release answer is also bound to the caller's original peer, lease and
public connection generation. Its observed platform detail reaches the public
lifecycle terminal directly from that answer, without waiting for event delivery.
The public cleanup receipt remains `state` and `failures`; an unobserved reason
remains absent, and a refused release retains ownership for retry.

Migration from earlier candidates: omission selects native owner binding, not
scan-only admission. Actual LE lifecycle and strict discovery support still
require the corresponding implemented daemon mechanisms; automatic owner
binding does not create those mechanisms or claim readiness. A retired manager
never transfers its leases to a replacement daemon. Construct a fresh manager
to resolve the replacement owner after the old ownership is settled. There is no
legacy policy mode. The same policy applies to a process host's borrowed managers
and native continuation because they share its central. Policy is BlueZ-only;
CoreBluetooth and WinRT reject it.

Accepted token-bound LE connect/release replies remain owned when a caller cancels.
An exact terminal release observation may remain as one peer/generation fact
after native obligations reach zero, so an original cancelled or concurrent
waiter can consume its own answer. The matching public transition consumes it;
newer peer admission supersedes it. This retained fact is not a live native lease
or ACK maintenance debt, and it cannot supply a reason for a newer connection.
An indeterminate reply is not permission to resend the effect or acquire a new
generation; a refused release stays retryable. Resolving an unknown address uses
separately owned, adapter-scoped LE discovery, never `ConnectDevice`. Its accepted
start/stop replies also survive cancellation. A refused discovery stop remains
cleanup debt and is reported by transport close rather than logged as success.
All resulting peer identities remain fenced to the original daemon owner.

### Linux initial deferred acquisition

Source daemon `5.87-ubm.10` includes optional observer revision 1, introduced in `5.87-ubm.5`, on
`org.unifiedblemanager.LinuxAuthority1`: `GetLeAvailability` reports the current
monotonic advertisement sequence, and `LeAdvertisement` reports fresh
connectable LE advertisements with their device and sequence. The client
registers its owner-fenced observer before reading the sequence baseline, then
owns a separate LE discovery session. Only a matching fresh report admits the
existing token-bound connection route. Cached `Device1` objects, RSSI changes,
Classic reports and scan-response-only reports do not establish availability;
stock merged discovery observations remain bearer-ambiguous.

The instantiated backend probes this optional mechanism; older daemons retain
direct acquisition but report `capability.unsupported` for `when-available`.
Cancellation and the original deadline retain discovery cleanup obligations;
one peer's discovery sender cannot stop another peer's or a public scan's
session. Installing or replacing the daemon remains an explicit privileged host
decision, not an operation performed by the package. The authority tuple remains
`(1, 2, 1)`. Producer and private-bus validation are not physical qualification;
the retained `.4` physical receipts do not qualify this new observer.

LE lifecycle support does **not** establish authoritative GATT discovery
readiness. Stock BlueZ's aggregate `ServicesResolved`, exported service objects,
and MTU are insufficient to prove successful, current LE-specific discovery.
The strict discovery route additionally requires the version-1
`org.unifiedblemanager.LEGatt1.GetSnapshot` extension. It registers observation
before admission and brackets the entire graph with the same accepted ready
identity. Missing/unknown API is `capability.unsupported`, not readiness inferred
from cached objects. The bundled extension and its explicit preparation/deployment
requirements are described in [BlueZ LE GATT](BLUEZ_LE_GATT.md). Isolated build and
private-bus evidence do not establish physical-radio qualification.

Capabilities come from that instantiated central. Without LE authority,
`connection:direct` and its dependent `background:desktop-maintain-connection`
report `unsupported` with `bluez-le-bearer-attestation-required`; a static
platform table never overrides that refusal. Native continuation cannot bypass
the same connection boundary. Deterministic radios and other host backends keep
their own capability answers.

`busKind` reaches the core as the central's D-Bus bus. `'system'` is the default. `'session'` serves a BlueZ exported on the session bus (mock or sandboxed daemons). A build that cannot reach that bus answers `capability.unsupported`; it never falls back silently to the system bus. Any other value is `argument.invalid`.

`pairingGeneration` (a host-supplied `BluezPairingGenerationController`) is carried to the core. A pair that directs `secureConnections: 'require' | 'disallow'` then holds the adapter-wide generation for the ceremony, and the core restores the previous value afterwards. Without a controller, a directed generation is `capability.unsupported`. The package never escalates on its own. While the generation is held, the setting applies to every pairing on that adapter.

### Adapter state, admission and adapter loss

The adapter snapshot reports what the OS says, in the 4.x vocabulary. CoreBluetooth `resetting` is power `resetting`. `unsupported` is availability and power `unsupported`, with authorization `unavailable`. `unauthorized` is authorization `denied`.

A CoreBluetooth central waits up to 10 s for its first usable state (powered on, not refused) before listing or creating succeeds. Otherwise it fails with `capability.unavailable`, platform code `adapter-initialization-timed-out`, as 4.x did.

Radio work is refused before any radio effect, with the 4.x per-OS admission:

- **CoreBluetooth** checks authorization first (`permission.denied`, `permission.restricted`, `permission.not-determined`), then availability (`adapter.unavailable`), then power (`adapter.powered-off`, `adapter.resetting`).
- **WinRT** checks availability first, then authorization, then power.
- **BlueZ** additionally verifies the pinned daemon's implemented Linux authority
  before connection/GATT admission. Scanning does not claim that capability.

Adapter loss invalidates affected connection, database and subscription generations;
it does not authorize guessing that an outstanding native release succeeded.
BlueZ owner replacement retires the original authority and fails closed. Old
tokens retain their original owner/device/generation, and cleanup never routes
them to a replacement daemon. A fresh manager resolves the replacement owner
and verifies its contract; old peer handles are not rebinding credentials.
Physical LE loss carries its authenticated generation and actual MGMT reason,
so a buffered old event cannot invalidate a newer connection. An ATT/database
invalidation is not proof of physical ACL termination.

The core publishes lifecycle, scan-end, security, write-readiness and adapter-reset events on bounded queues (4,096 each). A backend that falls behind is told how many it missed, and re-reads the core's own state rather than guessing: every live link's connection state and generation, and its database state (`connection-lost`, `database-changed`, or the adapter-loss sequence above while the adapter is lost); which scan the core still owns (a scan it no longer owns ends `source-failed`); and each watched peer's security state and write readiness. A link the core still reports live and current gets no event.

A subscription's `delivery.overflowPolicy` governs the core's buffer for that consumer too, and values the radio lost before the core could hold them count against it. With `error`, such a loss ends the stream with an `overflow` terminal carrying the counts, as a local overflow does. With `drop-oldest`, `drop-newest` or `latest`, the stream reports an overflow notice with the cumulative counts and keeps delivering.

A native notification may carry a [paired clock receipt](UNIFIED_SEMANTICS.md#ordered-notification-collections).
The desktop host preserves the original clocks through callback queues, fan-out
and ordered recording. A receipt identifies when the host observed the value.
Use the ordinal to order a collection even if wall time changes.
Sources without callback timing omit the receipt. The separate Linux
`AcquireNotify` byte stream does not supply callback receipts.

A notification value the binding hands over malformed ends that subscription's stream `source-failed` with `protocol.malformed`; it is never dropped.

Delivery is event-driven, as the 4.x native callbacks were. The addon wakes the provider as soon as it queues an advertisement, a notification value, or a lifecycle, adapter, reset, security, write-readiness or scan-end report. The provider's polls (5 ms for scans and notifications, 10 ms for the other core events) remain only as a safety net. When a link is lost, the database changes or the adapter is lost, every value the core still holds for a subscription is delivered in order before that stream's terminal.

A core error that carries the OS's own answer reports it as the 4.x platform identity: CoreBluetooth `{ domain: 'corebluetooth', code: <NSError code> }`, WinRT `{ domain: 'winrt', code, metadata: { hresult, gattStatus } }`, BlueZ `{ domain: 'bluez-dbus', code: <D-Bus error name> }`, with the OS message as `safeMessage`. An error with no OS answer carries `{ domain: 'desktop-rust-core', code: 'core-detail' }`.

### Option audit

The table distinguishes options forwarded to their native/core mechanism from
options rejected locally before dispatch. The option-audit tests assert zero
dispatch for refusal rows; provider/core regressions verify actual routing and
ownership for supported rows.

| Option                                                   | Behaviour                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Scan query / filters                                     | Required service UUIDs go to the OS scan filter on CoreBluetooth and BlueZ (`scanner.plan`). WinRT clears the OS advertisement service-UUID filter and matches those UUIDs in software. A caller's `localNamePrefix` also goes to the OS on BlueZ as the `SetDiscoveryFilter` `Pattern`, as the 4.x dbus-next backend sent it; CoreBluetooth and WinRT have no OS name filter. `Pattern` also matches an address prefix, so the OS only narrows. Name-prefix, manufacturer and address predicates always match in software as the final filter.                     |
| Scan `duplicatePolicy`                                   | Carried to the OS scan: `all` asks for every advertisement; `first` and `merged` ask the OS to filter repeats (BlueZ `DuplicateData: false`, CoreBluetooth `AllowDuplicates: NO`). `first` also delivers one sighting per peer per consumer. `merged` is the default of `scanForServices` / `scanUntil`.                                                                                                                                                                                                                                                            |
| Scan `platform` options                                  | `capability.unsupported` (not registered)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Scan share / join                                        | One core scan fanned out to joined leases. A forged token is `ownership.denied`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `deliveryMode` `require-*`                               | Checked against the characteristic's properties before any dispatch (`gatt.property-not-supported`). The delivery a value reports is what the core observed.                                                                                                                                                                                                                                                                                                                                                                                                        |
| Write without response                                   | Resolves `commitState: 'unknown'` (never `confirmed`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Descriptor write without response                        | `capability.unsupported`, as the legacy WinRT addon answered: descriptors are written with a response                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Connection `intent: 'when-available'`                    | macOS uses a pending CoreBluetooth request; Windows acquires `GattSession.MaintainConnection` before GATT discovery and awaits actual `ConnectionStatusChanged`. Linux uses the optional maintained-daemon LE observer described below before token-bound acquisition. All retain the original deadline/AbortSignal and scoped cleanup. These are initial-acquisition mechanisms, not automatic post-loss reconnect. Older Linux daemons without the observer report `capability.unsupported`; cached records and stock merged discovery signals cannot substitute. |
| Connection `preferredPhy`                                | `capability.unsupported`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Connection `transport` other than `le`/`auto`            | `argument.invalid`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `bluezBus` / `pairingGeneration` on a non-BlueZ provider | `argument.invalid`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Unknown `busKind` (BlueZ)                                | `argument.invalid`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `restoration`                                            | refused by the Node host                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |

Cancellation: an aborted `AbortSignal` cancels exactly the in-flight core operation, through a ticket the host mints before the call. An abort before admission ends the operation with `operation.aborted` and no radio call. A caller deadline crosses to the core as a relative budget. Connection acquisition without a deadline is unbounded for both intents: it waits for the native result or cancellation; other operations retain their documented liveness backstops.

On Windows, abort or expiry of discovery stops the public wait while retaining
its exact native query. The library does not call WinRT `Cancel` for these
queries: its `Canceled` status can precede completion of internal characteristic
initialization. While that work remains pending, disconnect and replacement
discovery report a cleanup refusal rather than closing its service. Ownership
remains with the connection, and cleanup can be retried after native completion.
Windows may read descriptor metadata while materializing characteristics; the
library does not initiate pairing or explicitly read those descriptor values.

Windows admits ordinary OS-managed with-response writes up to 512 bytes;
commands use `GattSession.MaxPduSize` − 3. Linux uses the same 512-byte request
bound and reported MTU − 3 for commands. When BlueZ withholds MTU, it admits
both write modes up to 512 bytes and lets the OS answer; the effective-MTU query
and `maximumWriteLength('without-response')` still report
`capability.unavailable`, not an invented measurement. Explicit
prepared/reliable transactions remain refused.

Characteristic operation properties and access requirements are separate facts.
When the desktop source does not report the security flags needed to determine
read or write access, that requirement is `unknown`, even if the operation is
supported. CoreBluetooth and WinRT property-only discovery does not establish
that a read or write avoids OS-managed pairing.

### Parity with the 4.x desktop backends

Every capability the TypeScript CoreBluetooth, WinRT and dbus-next BlueZ backends offered is tracked in `DESKTOP_RUST_CORE_PARITY`, which `unified-ble-manager/testing` exports (no production entrypoint exports it). Runtime registration reads the instantiated central's `runtimeCapabilityStates`, not the static OS diagnostic table, and is narrowed to mechanisms this provider wires. The native snapshot accepts all four canonical states. Connection refusals retain `unavailable` versus `unsupported` and the instance's reason; a native `supported` mechanism does not by itself promote the public provider's deterministic evidence label.

**Implemented on the Rust path:**

- Scanning: the OS service-UUID scan filter on CoreBluetooth and BlueZ; on WinRT the OS advertisement service-UUID filter stays empty and the software filter admits the requested services; software name, manufacturer and address filters; scan share/join; first-sighting duplicates.
- Events: `connection-lost` and `database-changed`.
- Adapter: power, authorization (macOS, Windows), watch, and enumeration/selection.
- Operations: exact in-flight cancellation; an honest without-response commit state; the `require-*` delivery check. WinRT additionally carries hard requirements separately from soft preferences to the first CCCD write; without a preference it defaults to notification when both modes are available.
- Connection: CoreBluetooth connected RSSI; per-mode maximum write length and ordinary OS-managed writes; initial `when-available` acquisition on all three desktop OSes (Linux requires the optional maintained-daemon LE observer).
- Advertisements: solicited and overflow UUIDs and `connectable` (macOS).
- Security (Windows, Linux): state, pair, cancel, unpair and security events, plus the BlueZ pairing-generation controller.
- Linux: address targeting, advertisement address type, extended characteristic flags and access requirements, and the priority/parameter reasons.
- macOS: the write-without-response readiness watch (`DesktopCentral::write_readiness`). It is registered only where the core reports a readiness signal.
- Windows: the scan-terminated event, from the core's scan source-closed terminal.
- Linux: adapter listing and selection on the session bus (`list_adapters_on`).

Characteristic operation properties and access requirements are separate facts.
When the desktop source does not report the security flags needed to determine
read or write access, that requirement is `unknown`, even if the operation is
supported. In particular, CoreBluetooth and WinRT property-only discovery does
not establish that a read or write avoids OS-managed pairing.

- LEGACY-AUDIT-1:
  - the adapter-loss teardown and generation advance;
  - admission errors;
  - the CoreBluetooth first-state wait;
  - `resetting` / `unsupported` states;
  - `merged` scans that reach the OS duplicate filter, and LE-only BlueZ scans;
  - repeated service, characteristic and descriptor UUIDs that keep their instances;
  - uncached WinRT service, characteristic, and descriptor discovery. Descriptors use `GetDescriptorsWithCacheModeAsync(Uncached)`. Success returns the list Windows returned, including an empty list when the peer has none. Any other status is an error. An interrupted wait retains its native query and prevents premature service close, as described above. The library does not initiate pairing or explicitly read descriptor values. The Windows native target and Node live route were verified on the Windows VM with a USB radio and simulated RF peripheral; Bun CJS also passes the default 14-service profile. Bun ESM passes a 13-service fixture with the BlueZ MIDI plugin excluded; on the default profile its encrypted MIDI metadata discovery can time out. Cleanup then promptly reports retained `discovery-retirement-pending` debt instead of closing a service still in native use. This is not a physical H10 receipt;
  - maximum write length without discovery;
  - WinRT selection of any listed adapter, with its `deployment`;
  - the 4.x backend and adapter ids;
  - the `unsupported` rows that keep their 4.x reasons.

  The rows with kept reasons are CoreBluetooth `connection:request-mtu` (`corebluetooth-auto-negotiated-mtu`), `connection:effective-mtu` and `connection:phy`, and BlueZ `security:pairing-generation`. The BlueZ row carries the privilege explanation without a host controller, and the adapter-wide blast radius with one. The vendored btleplug patches the loaded core links are reported as `diagnostics.btleplugPatches`.

**rc.21 remediation and qualification:** the complete review denominator and current unresolved verification obligations are recorded in [RC21_REMEDIATION.md](review/RC21_REMEDIATION.md). Source implementation, deterministic checks and physical qualification remain distinct; an implemented parity row does not close an unexecuted scenario. `__tests__/backends/desktop/desktop-parity-blockers.test.js` requires a probe for a blocked row. The physical checks listed under [Verification](#verification) remain separate release obligations.

## Native continuation in a trusted process host

The explicit `createCoreBluetoothProcessHost`, `createWinRtProcessHost`, and
`createBluezProcessHost` factories select one adapter and retain one native
central/backend for the process lifetime. `host.createManager()` returns an
ordinary public manager borrowing that owner; destroying it releases its own
resources, not another manager or the native continuation. Trusted main-process
routers can use `host.createInternalManager()` with the same ownership authority.
The ordinary one-call manager factories keep their existing lifetime semantics.

### Trusted WinRT native failure evidence

`createWinRtBleManager`, `createWinRtProcessHost`,
`createNativeWinRtBackendProvider`, and the Electron-main WinRT provider accept
the host-only `failureEvidenceStore: { directory, maxBytes }` option. It is
installed in the native WinRT manager before the radio opens, using the
specified private directory and decimal positive byte budget. Pass it only
from trusted Node or Electron-main code; renderer IPC has no corresponding
option and must never carry a filesystem path. Supplying it to CoreBluetooth
or BlueZ fails `capability.unsupported` before an addon/radio open, rather
than silently attaching only the continuation ledger. This store retains exact
native source evidence; it does not replace the separately configured durable
continuation ledger or its receipt lifecycle.

Use `host.continuation` for native execution and explicit backlog claims.
`host.continuationAccess` is the narrow canonical-envelope bridge for an
authenticated renderer: preparation and acknowledgement remain separate.
Host destruction immediately seals new manager/execute/storage-configuration
admission, revokes borrowing managers, and closes the native owner. Failed
cleanup retains the same host for retry. Status and explicit claims remain
available after closure; destroying the host does not implicitly consume a
volatile backlog or acknowledge/delete a durable journal. A confirmed parent
release permits exact retained child cleanup without reopening the radio.

If initialization fails while cleanup is still owned,
`DesktopProcessHostInitializationError` preserves `originalCause`,
`cleanupCause`, and `retryCleanup()`. Retain and retry that handle until its
receipt is `released`; it never opens a replacement radio. An ordinary
initialization error retains no JavaScript process-host/central cleanup handle:
it either precedes that allocation or follows confirmed compensation. Native
radio-open failures still follow the platform's documented partial-open cleanup
policy; this is not a claim that all OS bookkeeping has disappeared.
Offline recording retrieval continues to use the separate existing recording
store factory, without creating a process host or opening BLE.

For an authenticated application bridge, `createNativeContinuationControl(access)`
provides the same `execute`, `status`, and `claim` decoding without exposing a
central or filesystem configuration. The access supplies `execute(peerId,
declarationJson)`, `describeBacklog()`, `prepareClaim(maxItems, maxBytes)`, and
`acknowledgeClaim(token)`, returning the existing canonical native envelopes.
It is also exported from `/electron/renderer` and `/tauri`; those entrypoints
export `createNativeContinuationRecordingController` for ID-only offline journal
controls. These helpers do not install a transport or authenticate its caller:
the trusted host must enforce sender authorization and response bounds.

Run the claim helper on the receiving side. It returns each decoded retained
prefix without acknowledging it. After the application accepts every record,
call its `acknowledge()` and retry that same function if the reply is uncertain.
Claim again until the receipt reports disposal, including cleanup-generated tails.
Coordinate a single consumer across bridge instances. See [BACKGROUND.md](BACKGROUND.md)
for migration and in-memory recovery limits.

For a recorder that must keep collecting while its UI is absent, the trusted
host can attach a native continuation controller to its **already-open** Rust
central. Node/BlueZ, Node/CoreBluetooth, Node/WinRT and Electron main export the
same controller. It never opens another radio. `loadDesktopCoreBinding` verifies
the packaged addon's build identity before the host opens its central.

Pass the exact peer ID reported by the selected radio. Native identity parsers
enforce their canonical spelling before connection admission (for example,
lowercase CoreBluetooth UUIDs). A noncanonical alias fails with
`argument.invalid` and the canonical identity in its detail, before a lease or
physical connection is created. Opaque radio IDs are not globally case-folded.

```ts
import { loadDesktopCoreBinding, createNativeContinuationController } from 'unified-ble-manager/node/corebluetooth'

const binding = await loadDesktopCoreBinding({
  platform: 'corebluetooth',
  operationPrefix: 'direct-gatt'
})
const central = await binding.openProduction({
  owner: 'application-native-recorder',
  platform: 'corebluetooth',
  adapterId: null
})
const continuation = createNativeContinuationController(central)
await continuation.execute({
  onAppearance: 'native',
  // Use the observed peer ID unchanged: Apple UUID, WinRT MAC, or BlueZ
  // adapter-scoped ID such as hci1/dev_AA_BB_CC_DD_EE_FF.
  peerId: '11111111-2222-3333-4444-555555555555',
  resubscribe: [
    {
      serviceUuid: '0000180d-0000-1000-8000-00805f9b34fb',
      serviceOccurrence: 1,
      characteristicUuid: '00002a37-0000-1000-8000-00805f9b34fb',
      characteristicOccurrence: 1
    }
  ]
})

// Call later, when the application is ready to take over these buffered values.
async function finishRecording() {
  const backlog = await continuation.claim({ maxItems: 256, maxBytes: 65536 })
  console.info(backlog.values, backlog.streamEnds, backlog.afterCutoffLoss)
  // Process the complete decoded backlog; inspect cleanup outcome.
  return backlog
}

// At application shutdown, after every other user of this central has finished:
async function shutdownRecorderHost() {
  const cleanup = await central.close()
  if (cleanup.state !== 'released') throw new Error('Central cleanup needs a retry')
}
```

For BlueZ or WinRT, import their explicit Node entrypoint and pass the matching
`platform` (`bluez` or `winrt`) and operation prefix. Reuse the central your
custom host already owns; do not open this recorder beside a second manager
for the same radio.

`status()` exposes the bounded queued-data count, the last collection error and
the native recovery outcome. Recovery runs in Rust without a JavaScript pump,
using the same declared selectors and authoritative retryability as mobile.
`claim()` seals intake, decodes the complete native backlog and automatically
acknowledges it. Inspect the returned cleanup outcome. The additive
`claimRetainedV1()` instead returns an ordered retained prefix for the caller to
process before explicit acknowledgement; repeat until the receipt confirms
cleanup. It requires separately versioned native operations and fails closed
when they are absent. See [the handoff contract](BACKGROUND.md#draining-what-the-wake-collected)
for retry, lifecycle and loss semantics. Report control loss, overflow terminals
and after-cutoff loss; a buffer is not a promise of lossless recording.

The default backlog is bounded process memory, **not durable storage**. For
opt-in durable collection, first call `continuation.recordings(privateDirectory)`
on this same central, then include `recording: { id, maxBytes, maxRecords }`
in the native declaration. The trusted host chooses its private directory;
never forward an arbitrary renderer path. Data records go to the bounded
journal instead of the volatile data queue, and native claims retain a recording
ID without reading or acknowledging that independent journal.

The returned recording controller exposes `status`, `prepare`, `acknowledge`,
`stop` and `clear`. Save or process a prepared batch before acknowledging its
exact token. `stop` ends recording admission, not radio ownership; its receipt
says `radioRelease: 'not-requested'`. After central cleanup or a process restart,
`openNativeContinuationRecordings(binding, privateDirectory)` from the same
explicit Node entrypoint opens the journal without enumerating or creating a
radio. It verifies the native binding identity as usual. The journal is plaintext
(`encrypted: false`); quotas and storage failures are explicit. See the
[durable storage contract](BACKGROUND.md) for bounds, protection and failure
semantics. Generic declared `setup` steps can restore an application protocol
after resubscription; UBM itself contains no Polar command recipe.

An independently opened desktop recording controller may expose additive
`releaseIdle()`. It releases eligible cached native file handles for that private
directory without deleting durable rows. Handles with live owners or unfinished
evidence remain retained; later recording calls reopen released journals from
their existing bytes.

Keep the owning process and central alive while collecting. OS service registration, process
relaunch and persistence of the standing declaration remain explicit host
integration; this API does not install a daemon, elevate privileges or promise
collection after process death. Ordinary one-call manager factories therefore
still refuse non-default `background.continuation` options: they have no
configured native process-lifetime owner. Package SemVer does not qualify
untested radios; see [background execution](BACKGROUND.md).

## Advanced provider construction

> **Maintainer/host-authoring reference — not ordinary application construction.**
> Use the one-call factories above for application code. This provider example
> is for maintainers implementing a host integration or authors wiring an
> explicitly selected backend; it is not the normal application recipe.

```ts
import { createBleManagerFromProvider, DEFAULT_BLE_MANAGER_OPTIONS } from 'unified-ble-manager/advanced'
import {
  coreBluetoothCompatibility,
  createNativeCoreBluetoothBackendProvider
} from 'unified-ble-manager/node/corebluetooth'

const now = () => performance.now()
const provider = createNativeCoreBluetoothBackendProvider({ now })
const adapters = await provider.listAdapters()
if (adapters[0] === undefined) {
  throw new Error('No CoreBluetooth adapter is available.')
}

const manager = await createBleManagerFromProvider(
  {
    provider,
    selection: { selectedAdapterId: adapters[0].adapterId },
    coreCompatibility: coreBluetoothCompatibility,
    manager: {
      clientId: 'node-corebluetooth-client',
      managerId: 'node-corebluetooth-manager',
      ownerMode: 'owning'
    }
  },
  { ...DEFAULT_BLE_MANAGER_OPTIONS, now }
)
```

WinRT has the same shape, with `createNativeWinRtBackendProvider` and `winRtCompatibility` from `unified-ble-manager/node/winrt`. BlueZ:

```ts
import { createDbusNextBluezBackendProvider } from 'unified-ble-manager/node/bluez'

const provider = createDbusNextBluezBackendProvider({ busKind: 'system', now })
```

The name `createDbusNextBluezBackendProvider` is historical: it returns the shared Rust core provider, and no dbus-next transport is involved. All three are `createDesktopRustCoreBackendProvider({ platform, owner, now })` underneath, which every desktop entrypoint also exports. Deterministic suites use `createTestDesktopRustCoreBackendProvider` from `unified-ble-manager/testing` instead, which additionally accepts the synthetic radio and the binding, platform and first-state-timeout seams.

Then scan and GATT through the same `BleManager` as React Native. Await `manager.destroy()` when the process session ends. Its cleanup record reports every release failure the core recorded.

Failed cleanup does not reopen admission or discard native ownership. Retain the owner and retry teardown when its receipt reports incomplete release. Desktop shutdown retains unresolved scan, subscription and event-transport obligations; a later confirmed release clears current cleanup debt without erasing earlier diagnostics.

A confirmed Linux link release is still published even when disconnect reports a separate discovery-cleanup error. The released link permits a fresh connection; discovery cleanup remains independently owned and manager teardown retains that debt until its release is confirmed. A cleanup refusal never turns a confirmed physical release back into an unconfirmed link.

Discovery cleanup and token-bound link release are driven independently. A held discovery reply cannot prevent the native link release from starting or withhold its confirmed physical answer. When that answer arrives before discovery cleanup completes, disconnect reports the still-pending cleanup separately without inventing an OS refusal; manager teardown retains and retries the original discovery owner.

Shutdown reports the final owned cleanup state: when its final transport retry confirms discovery cleanup, that confirmation supersedes the earlier refusal instead of leaving a stale release failure. Persistent or indeterminate debt remains reported; if final transport accounting times out, the earlier cleanup causes remain visible alongside the timeout.

Failed or cancelled Linux initial availability requests retire their dedicated discovery sender once cleanup confirms it is idle, including failures before discovery starts. Queued requests and unconfirmed cleanup debt keep their owner registered for later teardown.

Linux final discovery teardown attempts independent peer and address owners concurrently: one pending Stop reply cannot prevent the others from being attempted. Cancellation retains pending replies and unresolved ownership for a later teardown retry.

If the bus confirms that a discovery session's captured unique daemon owner disappeared, that session's obligation is retired without contacting the replacement daemon. A live daemon's refusal or an unavailable owner probe does not prove retirement and leaves cleanup retryable.

WinRT retries only unconfirmed handler, watcher and maintained-session cleanup stages. Additional leases reuse a healthy maintained session. If opening a watcher fails and compensating cleanup is also refused, a process-owned cleanup vault retains that partial watcher for the next native radio open or explicit close on the same adapter. An unrelated adapter does not inherit that cleanup debt. There is no background retry loop; without either trigger, the retained owner lasts until process exit. These ownership rules do not constitute Windows physical-radio qualification.

## Verification

Hardware-free (any host): `pnpm test:package` drives the provider through the real addon on its deterministic synthetic radio. Every verb executes in Rust. The first-party TCK legs that `unified-ble-manager/testing` exports (`createCoreBluetoothFirstPartyTckRegistration`, `createBluezFirstPartyTckRegistration`, `createWinRtFirstPartyTckRegistration`) run the same way: the `/testing` provider (`createTestDesktopRustCoreBackendProvider`) over the addon's synthetic radio, never a production open. They are deterministic proof only.

Clean packed consumer, run from the checkout:

```sh
pnpm native:refresh                                   # canonical consuming build
pnpm prepack && npm pack --pack-destination /tmp/ubm-pack
node scripts/ci/napi-clean-tarball-acceptance.js --tarball /tmp/ubm-pack/unified-ble-manager-*.tgz --pm npm --negative
node scripts/ci/napi-clean-tarball-acceptance.js --tarball /tmp/ubm-pack/unified-ble-manager-*.tgz --pm pnpm --negative
```

The default `--probe identity` stops before any radio open. It loads the prebuild from the installed package, verifies identity, and drives a synthetic scan/connect/discover/subscribe/notify round trip in Rust. It is safe in a process without Bluetooth permission. `--probe radio` calls this OS's public no-options factory on the real adapter. Run it from a Bluetooth-authorized terminal on macOS: a headless host passes with `adapter.unavailable`.

`node scripts/ci/bun-packed-desktop-acceptance.js` requires a sealed release
prebuild assembled by the canonical release consumer. It installs the packed
package in a fresh consumer and runs CommonJS and ESM under Node and Bun
1.4.2. Each probe joins the installed OS-specific public factory and production
desktop provider to the real addon, with an explicitly synthetic native radio.
The joined route checks scan/GATT events, cancellation, deadlines and late
completion, bounded overflow, stale discovery handles, reconnect, two logical
owners, failed cleanup and retry, adapter loss and zero native resources after
destroy. Windows also reads and watches native connection parameters. Its native
`GetConnectionParameters` all-zero disconnected answer reports `connection.lost`
from both snapshot and callback routes, retaining the raw getter fields under
`platform`. Zero latency on a nonzero interval/timeout remains valid; generic
malformed samples still fail the shared numeric guard. CI runs
the packed qualifier on Linux, macOS and Windows. These integration receipts
remain separate from physical-radio qualification and retained support labels.

Physical checks still outstanding: a peripheral session per OS (scan, connect, discover, notify, write, disconnect); pairing on Windows and Linux, including the BlueZ pairing-generation controller; the Windows scan-terminated event when the radio is turned off; and a session-bus BlueZ under `dbus-run-session`.

## Electron

Do not load a Node radio factory from a renderer. See [`ELECTRON.md`](ELECTRON.md).

## Trusted peer-notification failure recovery

The desktop Rust provider's expert recovery handle returns a
`DesktopPeerNotificationFailureRecoveryOffer`. Its `descriptor` is the opaque
source-time read/ack authority; its `error` is the original typed producer
error, including platform metadata and ordered metadata entries. Hosts must
not replace that error with a generic recovery failure. After a transient
durable-stage refusal, only the trusted Node or Electron-main host may invoke
the provider's recovery path to retry the retained offer; renderer code has no
direct retry route. Read the exact retained bytes and acknowledge explicitly.

## Maintainers

[Current 5.0 authority](README.md#current-50-authority), [`PLATFORMS.md`](PLATFORMS.md).

## Connection observation ownership

A connection-parameter source failure ends its current watches with the
original error. A failed callback getter can be transient while its native
listener remains registered: a new watch performs a fresh native probe and
can recover that older fault. A newer fault arriving during the probe wins,
even when it has the same error fields. An ordinary snapshot read does not
clear source health. A closed source, or a source retired because its bounded
queue could not establish continuity, remains refused until a new valid source
observation or connection generation exists.

Events accepted during watch acquisition replace its delayed initial answer
and retain their native order. Native queue loss establishes a bounded source
boundary before reconciliation: older values cannot follow the current
snapshot as newer observations, but retained source failures keep their exact
cause, peer and connection generation. A second overrun during Tauri
reconciliation ends that stream explicitly rather than inventing continuity.

CoreBluetooth readiness polling follows the same ordering rule. A readiness
event accepted while a periodic probe or gap reread is pending supersedes both
its delayed value and its delayed error. Watch close and link loss retire the
probe's publication right and its retry timer.

### Windows PHY observation

On Windows 11 build 22000 or later, `connection.controls.readPhy()` reads the
current transmit and receive PHY separately through `GetConnectionPhy` when
the API is present at runtime. The capability is limited to observation:
`requestPhy()` and connection-time preferred PHY selection remain unsupported.
An absent API reports `capability.unavailable` with
`winrt-connection-phy-requires-windows-11-22000`; a disconnected all-false
native answer reports link loss, never an invented default PHY. Node, Bun,
Electron and Tauri use this same measured route. Compilation and synthetic
routing tests remain distinct from physical PHY qualification.

### Interrupted Windows discovery

A discovery deadline or cancellation requests cancellation of its native service,
characteristic, inclusion and descriptor queries. The native operation's terminal
state determines when its GATT service objects may close. While a query remains
active, explicit cleanup reports its retained obligation instead of calling a
blocking service close. Retry cleanup through the same owner. A cancellation
refusal preserves its HRESULT and query stage; a cleanup refusal alone does not
prove physical link loss. Live Windows verification of the current correction is
pending in the rc.21 remediation record.
