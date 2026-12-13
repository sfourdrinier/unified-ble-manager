# API Report — unified-ble-manager (root)

> Reviewed against the current `src/public` façade. Host construction lives in
> explicit host entrypoints; advanced/backend authoring types are not root API.

```ts
export interface BleManager {
  readonly capabilities: BleCapabilities
  readonly adapter: BleAdapter
  readonly diagnostics: BleDiagnostics
  readonly peers: BlePeerDirectory
  readonly security: BleSecurity
  readonly discovery: BleDiscoveryInfo
  destroy(): Promise<CleanupRecord>
  scan(options?: ScanOptions): Promise<ScanSession>
  find(options?: FindOptions): Promise<BlePeer>
  choose(options?: ChooseOptions): Promise<BlePeer>
  connect(peer: BlePeer | string | PeerReference, options?: ConnectOptions): Promise<BleConnection>
  withConnection<T>(
    peer: BlePeer | string | PeerReference,
    options: ConnectOptions,
    action: (connection: BleConnection) => Promise<T>
  ): Promise<T>
  withScan<T>(options: ScanOptions, action: (scan: ScanSession) => Promise<T>): Promise<T>
  withDiscoveredConnection<T>(
    peer: BlePeer | string | PeerReference,
    options: ConnectOptions,
    action: (scope: { connection: BleConnection; gatt: GattDatabase }) => Promise<T>
  ): Promise<T>
}

export interface BlePeer {
  readonly id: string
  readonly name: string | null
  readonly rssi: number | null
  readonly reference: PeerReference | null
  readonly sources: readonly PeerSource[]
  readonly lastAdvertisement: NormalizedScanObservation | null
  readonly state?: BlePeerState
}
export interface BleConnection {
  readonly peer: BlePeer
  readonly connectionGeneration: string
  readonly lifecycleEvents: AsyncIterable<BleConnectionEvent>
  readonly controls: BleConnectionControls
  discover(options?: OperationOptions): Promise<GattDatabase>
  rediscoverGatt(options: RediscoverGattOptions): Promise<GattDatabase>
  disconnect(): Promise<CleanupRecord>
  release(): Promise<CleanupRecord>
}
export interface BleConnectionControls {
  readRssi(options?: OperationOptions): Promise<RssiObservation>
  effectiveMtu(): Promise<MtuObservation>
  requestMtu(mtu: number, options?: OperationOptions): Promise<MtuNegotiation>
  maximumWriteLength(mode: WriteMode): Promise<MaximumWriteLengthObservation>
  requestPriority(priority: ConnectionPriority, options?: OperationOptions): Promise<ConnectionPriorityResult>
  readPhy(options?: OperationOptions): Promise<PhyObservation>
  requestPhy(preference: PhyPreference, options?: OperationOptions): Promise<PhyUpdateResult>
  parameters(): Promise<ConnectionParametersObservation>
  parameterEvents(): AsyncIterable<ConnectionParametersObservation>
  requestSubrate(mode: SubrateMode, options?: OperationOptions): Promise<SubrateResult>
  writeReadiness(mode: 'without-response'): AsyncIterable<WriteReadinessEvent>
}
export interface GattCharacteristic {
  readonly uuid: string
  readonly occurrence: number
  readonly service: GattService
  readonly properties: GattCharacteristicProperties
  readonly access: GattAccessRequirements
  readonly descriptors: readonly GattDescriptor[]
  read(options?: OperationOptions): Promise<Uint8Array>
  write(value: Uint8Array, options?: GattWriteOptions): Promise<GattWriteReceipt>
  writeWhenReady(value: Uint8Array, options?: OperationOptions): Promise<GattWriteReceipt>
  writeLong(value: Uint8Array, options?: LongWriteOptions): Promise<GattLongWriteReceipt>
  subscribe(options?: GattSubscribeOptions): Promise<GattSubscription>
  withSubscription<T>(options: GattSubscribeOptions, action: (subscription: GattSubscription) => Promise<T>): Promise<T>
  descriptor(uuid: UuidInput, selector?: OccurrenceSelector): GattDescriptor
}
export interface RediscoverGattOptions extends OperationOptions {
  readonly reason: 'service-changed' | 'manual'
}
export type ConnectionPriority = 'low-power' | 'balanced' | 'high-throughput'
export type WriteMode = 'with-response' | 'without-response'
export interface RssiObservation extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly rssi: number | null
}
export interface MtuObservation extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly attMtu: number | null
  readonly payloadBytes: number | null
  readonly platformPduBytes: number | null
}
export interface MtuNegotiation extends BleControlObservationMetadata {
  readonly state: 'accepted' | 'rejected' | 'unavailable' | 'unsupported'
  readonly requestedMtu: number
  readonly observation: MtuObservation | null
}
export interface MaximumWriteLengthObservation extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly mode: WriteMode
  readonly maximumWriteLength: number | null
}
export interface ConnectionPriorityResult extends BleControlObservationMetadata {
  readonly state: 'accepted' | 'rejected' | 'unavailable' | 'unsupported'
  readonly requested: ConnectionPriority
}
export interface PhyPreference {
  readonly tx?: BlePhy
  readonly rx?: BlePhy
}
export interface PhyObservation extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly tx: BlePhy | null
  readonly rx: BlePhy | null
}
export interface PhyUpdateResult extends BleControlObservationMetadata {
  readonly state: 'accepted' | 'rejected' | 'unavailable' | 'unsupported'
  readonly requested: PhyPreference
  readonly observation: PhyObservation | null
}
export interface ConnectionParametersObservation extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly intervalMs: number | null
  readonly peripheralLatency: number | null
  readonly supervisionTimeoutMs: number | null
  readonly subrateFactor: number | null
  readonly connectionEventLengthMs: number | null
}
export type SubrateMode = 'default' | 'low-latency' | 'low-power'
export interface SubrateResult extends BleControlObservationMetadata {
  readonly state: 'accepted' | 'rejected' | 'unavailable' | 'unsupported'
  readonly requested: SubrateMode
  readonly observation: ConnectionParametersObservation | null
}
export interface WriteReadinessEvent extends BleControlObservationMetadata {
  readonly state: 'measured' | 'unavailable' | 'unsupported'
  readonly mode: 'without-response'
  readonly ready: boolean | null
}
export interface BleControlObservationMetadata {
  readonly connectionGeneration: string
  readonly observedAtMonotonicMs: number
  readonly source: BleObservationSource
  readonly authority: string
  readonly limitations: readonly Limitation[]
}
export type BleObservationSource = 'backend' | 'platform' | 'core' | 'unknown'
export interface ScanSession {
  readonly plan: ScanPlan | null
  readonly observations: PublicBoundedAsyncStream<PublicScanObservation>
  readonly events?: AsyncIterable<DiscoveryEvent>
  readonly state: AsyncIterable<ScanStateEvent>
  stop(): Promise<CleanupRecord>
}
export type DiscoveryEvent =
  | { readonly kind: 'observed'; readonly peer: BlePeer }
  | {
      readonly kind: 'lost'
      readonly peer: BlePeer
      readonly lastObservedAt: number
      readonly derivedAt: number
      readonly reason: 'observation-timeout'
    }
  | {
      readonly kind: 'presence-tracking-overflow'
      readonly guarantee: 'reportLostAfterMs-completeness'
      readonly droppedEntries: number
      readonly droppedBytes: number
    }
export type ScanPlatformOptions =
  | AndroidScanPlatformOptions
  | { readonly kind: 'corebluetooth' }
  | { readonly kind: 'winrt' }
  | { readonly kind: 'web' }
  | { readonly kind: 'electron' }
  | { readonly kind: 'tauri' }
export interface AndroidScanPlatformOptions {
  readonly kind: 'android'
  readonly mode?: 'low-power' | 'balanced' | 'low-latency' | 'opportunistic'
  readonly callbackType?: 'all-matches' | 'first-match' | 'match-lost'
  readonly reportDelayMs?: number
  readonly legacy?: boolean
  readonly phy?: 'all-supported' | '1m' | 'coded'
}
export interface BleAdapter {
  readonly id: string | null
  state(): Promise<BleAdapterState>
  waitUntilReady(options?: AdapterReadinessOptions): Promise<BleAdapterState>
}
export interface BleDiscoveryInfo {
  readonly kind: 'continuous-scan' | 'system-chooser' | 'hybrid'
}
export interface OperationOptions {
  readonly signal?: AbortSignal
  readonly timeoutMs?: number
}
export interface ScanOptions extends OperationOptions {
  readonly query?: ScanQuery
  readonly duplicates?: 'coalesced' | 'all'
  readonly delivery?: StreamPolicy
  readonly observation?: { readonly reportLostAfterMs?: number; readonly includeRawAdvertisement?: boolean }
  readonly platform?: ScanPlatformOptions
}
export interface FindOptions extends OperationOptions {
  readonly query?: ScanQuery
  readonly select?: 'first' | ((peer: BlePeer) => boolean)
}
export interface ChooseOptions extends OperationOptions {
  readonly filters?: readonly ChooseFilter[]
  readonly optionalServices?: readonly (string | number)[]
  readonly acceptAllDevices?: boolean
}
export type {
  GattDatabase,
  GattService,
  GattCharacteristic,
  GattDescriptor,
  GattSubscription,
  GattValueEvent,
  GattWriteReceipt,
  GattSubscribeOptions
} from './gatt'
export type { BleCapabilities, CapabilityDescriptor, FeatureId } from './capabilities'
export type { BleDiagnostics, BleDiagnosticsSnapshot } from './diagnostics'
export type { BlePeerDirectory, PeerReference, PeerReferenceScope, PeerSource } from './peer-directory'
export class BleError extends Error {
  readonly code: BleErrorCode
  readonly domain: BleErrorDomain
  readonly operation: string
  readonly platform: PublicPlatformErrorDetail | null
  readonly recovery: BleRecovery
}
export function createConnectionSupervisor<Session = undefined>(
  manager: BleManager,
  peer: BlePeer | string | PeerReference,
  options: ConnectionSupervisorOptions<Session>
): ConnectionSupervisor<Session>
export type {
  ConnectionGate,
  ConnectionGateContext,
  ConnectionGateDecision,
  ConnectionSupervisor,
  ConnectionSupervisorEvent,
  ConnectionSupervisorOptions,
  ConnectionSupervisorSnapshot,
  ConnectionSupervisorState,
  RetryPolicy
}
```

All BLE payloads are bytes. Application operations use `AbortSignal` and
`timeoutMs`; cleanup is awaited and remains retryable when it reports
`release-failed`. The root package selects no radio backend.
## Verified exported symbols
<!-- This section is generated by scripts/docs/check-api-reports.js. -->
<!-- entrypoint: .; source: src/index.ts -->

- `AdapterReadinessOptions :: { readonly operation?: "scan" | "choose" | "connect" | "known-peers" | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `AndroidScanCallbackType :: "all-matches" | "first-match" | "match-lost"`
- `AndroidScanMode :: "low-power" | "balanced" | "low-latency" | "opportunistic"`
- `AndroidScanPhy :: "all-supported" | "1m" | "coded"`
- `AndroidScanPlatformOptions :: { readonly kind: "android"; readonly mode?: AndroidScanMode | undefined; readonly callbackType?: AndroidScanCallbackType | undefined; readonly reportDelayMs?: number | undefined; readonly legacy?: boolean | undefined; readonly phy?: AndroidScanPhy | undefined }`
- `BUILT_IN_FEATURE_CATALOG :: readonly BuiltInFeatureCatalogEntry[]`
- `BUILT_IN_FEATURE_IDS :: Readonly<{ discoveryContinuousScan: "discovery:continuous-scan"; discoverySystemChooser: "discovery:system-chooser"; discoveryAdvertisementWatch: "discovery:advertisement-watch"; scanPlatformOptions: "scan:platform-options"; peerResolveReference: "peer:resolve-reference"; peerAddressTargeting: "peer:address-targeting"; peerKnown: "peer:known"; peerSystemConnected: "peer:system-connected"; peerBonded: "peer:bonded"; peerOriginAuthorized: "peer:origin-authorized"; peerRestored: "peer:restored"; connectionDirect: "connection:direct"; connectionWhenAvailable: "connection:when-available"; connectionRssi: "connection:rssi"; connectionEffectiveMtu: "connection:effective-mtu"; connectionRequestMtu: "connection:request-mtu"; connectionPriority: "connection:priority"; connectionParameters: "connection:parameters"; connectionPhy: "connection:phy"; connectionSubrate: "connection:subrate"; securityState: "security:state"; securityPair: "security:pair"; securityCancelPairing: "security:cancel-pairing"; securityUnpair: "security:unpair"; securityCustomCeremony: "security:custom-ceremony"; securityPairingGeneration: "security:pairing-generation"; gattDescriptors: "gatt:descriptors"; gattIndications: "gatt:indications"; gattServiceChanged: "gatt:service-changed"; maximumWriteLength: "gatt:maximum-write-length"; longWrite: "gatt:long-write"; reliableWrite: "gatt:reliable-write"; writeWithoutResponseReadiness: "gatt:write-without-response-readiness"; highThroughputAcquire: "gatt:high-throughput-acquire"; backgroundAppleRestoration: "background:apple-restoration"; backgroundAndroidConnectedDeviceService: "background:android-connected-device-service"; backgroundDesktopMaintainConnection: "background:desktop-maintain-connection"; backgroundWakeOnAppearance: "background:wake-on-appearance"; backgroundNativeResubscribe: "background:native-resubscribe"; backgroundHeadlessTask: "background:headless-task"; backgroundWakeNotification: "background:wake-notification"; lifecyclePagePersistence: "lifecycle:page-persistence"; }>`
- `BackgroundContinuationDeclaration :: { readonly onAppearance: "native" | "record-only" | "headless-task" | "foreground-service"; readonly peerId?: string | undefined; readonly resubscribe: readonly BackgroundContinuationResubscribeSelector[]; readonly setup?: readonly ContinuationSetupStep[] | undefined; readonly link?: ContinuationLinkConfiguration | undefined; readonly recording?: ContinuationRecordingConfiguration | undefined; readonly headlessTaskName?: string | undefined; readonly foregroundService?: BackgroundContinuationForegroundService | undefined }`
- `BackgroundContinuationForegroundService :: { readonly notification: { readonly channelId: string; readonly channelName: string; readonly title: string; readonly body?: string | undefined; readonly icon?: string | undefined; } }`
- `BackgroundContinuationResubscribeSelector :: { readonly serviceUuid: string; readonly serviceOccurrence: number; readonly characteristicUuid: string; readonly characteristicOccurrence: number }`
- `BackgroundContinuationStrategy :: "native" | "record-only" | "headless-task" | "foreground-service"`
- `BleAdapter :: { readonly id: string | null; state(): Promise<BleAdapterState>; waitUntilReady(options?: AdapterReadinessOptions | undefined): Promise<BleAdapterState>; watchState(options?: AdapterWatchOptions | undefined): Promise<BleAdapterStateWatch> }`
- `BleAdapterState :: Omit<AdapterStateSnapshot<string>, "backendGeneration" | "updatedAt"> & { readonly backendGeneration: string; readonly updatedAt: number; }`
- `BleCapabilities :: { supports(id: BuiltInFeatureId): boolean; get(id: '${string}:${string}'): CapabilityDescriptor | undefined; require(id: BuiltInFeatureId): CapabilityDescriptor; list(): readonly CapabilityDescriptor[] }`
- `BleCommitUncertainty :: "not-dispatched" | "uncertain"`
- `BleConnection :: { readonly peer: BlePeer; readonly connectionGeneration: string; readonly lifecycleEvents: AsyncIterable<BleConnectionEvent>; readonly controls: BleConnectionControls; readonly discover: (options?: OperationOptions | undefined) => Promise<GattDatabase>; readonly rediscoverGatt: (options: RediscoverGattOptions) => Promise<GattDatabase>; readonly disconnect: () => Promise<CleanupRecord>; readonly release: () => Promise<CleanupRecord> }`
- `BleConnectionControls :: { readRssi(options?: OperationOptions | undefined): Promise<RssiObservation>; effectiveMtu(options?: OperationOptions | undefined): Promise<MtuObservation>; requestMtu(mtu: number, options?: OperationOptions | undefined): Promise<MtuNegotiation>; maximumWriteLength(mode: WriteMode): Promise<MaximumWriteLengthObservation>; requestPriority(priority: ConnectionPriority, options?: OperationOptions | undefined): Promise<ConnectionPriorityResult>; readPhy(options?: OperationOptions | undefined): Promise<PhyObservation>; requestPhy(preference: Readonly<{ readonly tx?: BlePhy | undefined; readonly rx?: BlePhy | undefined; }>, options?: OperationOptions | undefined): Promise<PhyUpdateResult>; parameters(): Promise<ConnectionParametersObservation>; parameterEvents(): AsyncIterable<ConnectionParametersObservation>; requestSubrate(mode: ConnectionSubrateMode, options?: OperationOptions | undefined): Promise<SubrateResult>; writeReadiness(mode: "without-response"): AsyncIterable<WriteReadinessEvent> }`
- `BleConnectionEvent :: { readonly kind: "connection-lifecycle"; readonly previous: ConnectionState; readonly current: ConnectionState; readonly cause: ConnectionLifecycleCause; readonly connectionGeneration: string; readonly sequence: number; readonly platform?: PublicPlatformErrorDetail | undefined }`
- `BleControlObservationMetadata :: { readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `BleControlObservationState :: "measured" | "unavailable" | "unsupported"`
- `BleDiagnosticTraceDocument :: { readonly format: "unified-ble-trace-v1"; readonly truncated: boolean; readonly records: readonly BleDiagnosticTraceRecord[] }`
- `BleDiagnosticTraceRecord :: { readonly ordinal: number; readonly time: number; readonly kind: "operation" | "resource" | "stream" | "attachment"; readonly event: string; readonly cause: string | null; readonly correlation: string | null; readonly redactedClient: boolean; readonly redactedPeer: boolean; readonly redactedPath: boolean; readonly redactedPayload: boolean }`
- `BleDiagnosticWarning :: { readonly code: string; readonly cause: string | null; readonly platform: PublicPlatformErrorDetail | null }`
- `BleDiagnostics :: { snapshot(): BleDiagnosticsSnapshot; resourceCounters(): BleResourceCounters; startTrace(): { stop(): Promise<BleDiagnosticTraceDocument>; }; warnings?: (() => readonly BleDiagnosticWarning[]) | undefined }`
- `BleDiagnosticsSnapshot :: { readonly trace: BleDiagnosticTraceDocument; readonly resourceCounters: BleResourceCounters }`
- `BleDiscoveryInfo :: { readonly kind: "continuous-scan" | "system-chooser" | "hybrid" }`
- `BleError :: typeof BleError`
- `BleManager :: { readonly capabilities: BleCapabilities; readonly adapter: BleAdapter; readonly diagnostics: BleDiagnostics; readonly peers: BlePeerDirectory; readonly security: BleSecurity; readonly discovery: BleDiscoveryInfo; readonly destroy: () => Promise<CleanupRecord>; scan(options?: ScanOptions | undefined): Promise<ScanSession>; find(options?: FindOptions | undefined): Promise<BlePeer>; choose(options?: ChooseOptions | undefined): Promise<BlePeer>; connect(peer: string | BlePeer | PeerReference | PeerAddress, options?: ConnectOptions | undefined): Promise<BleConnection>; withConnection<T>(peer: string | BlePeer | PeerReference | PeerAddress, options: ConnectOptions, action: (connection: BleConnection) => Promise<T>): Promise<T>; withScan<T>(options: ScanOptions, action: (scan: ScanSession) => Promise<T>): Promise<T>; withDiscoveredConnection<T>(peer: string | BlePeer | PeerReference | PeerAddress, options: ConnectOptions, action: (scope: { readonly connection: BleConnection; readonly gatt: GattDatabase; }) => Promise<T>): Promise<T> }`
- `BleManagerCreateOptions :: { readonly instanceId?: string | undefined; readonly adapterId?: string | undefined; readonly diagnostics?: DiagnosticsOptions | undefined; readonly randomBytes?: ((length: number) => Uint8Array<ArrayBufferLike>) | undefined; readonly restoration?: { readonly restorationId: string; readonly generation?: string | undefined; } | undefined; readonly background?: { readonly continuation?: unknown; } | undefined; readonly terminalEvidence?: { readonly maximumCanonicalBytes: number; readonly maximumDurableBytes: number; } | undefined }`
- `BleObservationSource :: "backend" | "platform" | "core" | "unknown"`
- `BlePeer :: { readonly id: string; readonly name: string | null; readonly rssi: number | null; readonly reference: PeerReference | null; readonly sources: readonly PeerSource[]; readonly lastAdvertisement: NormalizedScanObservation | null; readonly state?: BlePeerState | undefined }`
- `BlePeerDirectory :: { resolve(reference: PeerReference, options?: OperationOptions | undefined): Promise<BlePeer | null>; known(options?: KnownPeerQuery | undefined): Promise<readonly BlePeer[]>; connected(options?: KnownPeerQuery | undefined): Promise<readonly BlePeer[]>; bonded(options?: KnownPeerQuery | undefined): Promise<readonly BlePeer[]>; authorized(options?: KnownPeerQuery | undefined): Promise<readonly BlePeer[]>; restored(options?: KnownPeerQuery | undefined): Promise<readonly BlePeer[]> }`
- `BlePeerState :: { readonly reachability: "unknown" | "reachable" | "unreachable"; readonly connection: "connected" | "disconnected" | "unknown"; readonly bond: "unknown" | "unsupported" | "bonded" | "not-bonded"; readonly lastSeenAtMonotonicMs: number | null }`
- `BlePhy :: "le-1m" | "le-2m" | "le-coded"`
- `BleRecovery :: { readonly disposition: BleRecoveryDisposition; readonly actions: readonly RecoveryAction[] }`
- `BleRecoveryDisposition :: "none" | "retry-immediately" | "retry-with-backoff" | "after-state-change" | "after-user-action" | "caller-policy"`
- `BleResourceCounters :: { readonly activeScanControllers: number; readonly scanConsumers: number; readonly chooserSessions: number; readonly connectionLeases: number; readonly physicalLinks: number; readonly databaseSnapshots: number; readonly physicalCccdEnablements: number; readonly subscriptionConsumers: number; readonly queuedOperations: number; readonly dispatchedOperations: number; readonly retainedByteBuffers: number; readonly restorationRecords: number; readonly orphanedIpcOwners: number }`
- `BleRetryability :: "never" | "caller-decides"`
- `BleSecurity :: { state(peer: SecurityPeer, options?: OperationOptions | undefined): Promise<PeerSecurityState>; watch(peer: SecurityPeer): AsyncIterable<PeerSecurityEvent>; pair(peer: SecurityPeer, options?: PairOptions | undefined): Promise<PairResult>; cancelPairing(peer: SecurityPeer, options?: OperationOptions | undefined): Promise<SecurityCancelPairingResult>; unpair(peer: SecurityPeer, options?: OperationOptions | undefined): Promise<SecurityUnpairResult> }`
- `BuiltInFeatureId :: "discovery:continuous-scan" | "discovery:system-chooser" | "discovery:advertisement-watch" | "scan:platform-options" | "peer:resolve-reference" | "peer:address-targeting" | "peer:known" | "peer:system-connected" | "peer:bonded" | "peer:origin-authorized" | "peer:restored" | "connection:direct" | "connection:when-available" | "connection:rssi" | "connection:effective-mtu" | "connection:request-mtu" | "connection:priority" | "connection:parameters" | "connection:phy" | "connection:subrate" | "security:state" | "security:pair" | "security:cancel-pairing" | "security:unpair" | "security:custom-ceremony" | "security:pairing-generation" | "gatt:descriptors" | "gatt:indications" | "gatt:service-changed" | "gatt:maximum-write-length" | "gatt:long-write" | "gatt:reliable-write" | "gatt:write-without-response-readiness" | "gatt:high-throughput-acquire" | "background:apple-restoration" | "background:android-connected-device-service" | "background:desktop-maintain-connection" | "background:wake-on-appearance" | "background:native-resubscribe" | "background:headless-task" | "background:wake-notification" | "lifecycle:page-persistence"`
- `CapabilityDescriptor :: { readonly id: '${string}:${string}'; readonly state: FeatureState; readonly selectedSchemaRange: VersionRange<"capability-schema">; readonly implementationOrigin: "backend-native" | "core-emulated"; readonly tck: TckBinding; readonly evidence: EvidenceReceipt; readonly limitations: readonly Limitation[]; readonly limits: Readonly<Record<string, CapabilityLimit>> }`
- `ChooseFilter :: { readonly serviceUuids?: readonly (string | number)[] | undefined; readonly manufacturerData?: readonly { readonly companyIdentifier: number; readonly dataPrefix?: Readonly<Uint8Array<ArrayBufferLike>> | undefined; }[] | undefined; readonly localNamePrefix?: string | undefined }`
- `ChooseOptions :: { readonly filters?: readonly ChooseFilter[] | undefined; readonly optionalServices?: readonly (string | number)[] | undefined; readonly acceptAllDevices?: boolean | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `CleanupFailure :: { readonly resourceKind: string; readonly error: NormalizedBleError }`
- `CleanupRecord :: { readonly state: "released" | "release-failed"; readonly failures: readonly CleanupFailure[] }`
- `ConnectOptions :: { readonly intent?: ConnectionIntent | undefined; readonly transport?: "le" | "auto" | undefined; readonly preferredPhy?: readonly BlePhy[] | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `ConnectionGate :: { (context: ConnectionGateContext) => ConnectionGateDecision | Promise<ConnectionGateDecision> }`
- `ConnectionGateContext :: { readonly attempt: number; readonly adapter: BleAdapterState; readonly lastError: BleError | null; readonly lastDisconnect: BleConnectionEvent | null }`
- `ConnectionGateDecision :: "allow" | "pause" | "stop"`
- `ConnectionIntent :: "direct" | "when-available"`
- `ConnectionParametersObservation :: { readonly state: BleControlObservationState; readonly intervalMs: number | null; readonly peripheralLatency: number | null; readonly supervisionTimeoutMs: number | null; readonly subrateFactor: number | null; readonly connectionEventLengthMs: number | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `ConnectionPriority :: "low-power" | "balanced" | "high-throughput"`
- `ConnectionPriorityResult :: { readonly state: "unavailable" | "unsupported" | "accepted" | "rejected"; readonly requested: ConnectionPriority; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `ConnectionSupervisor :: { readonly events: PublicBoundedAsyncStream<ConnectionSupervisorEvent<Session>>; readonly snapshot: ConnectionSupervisorSnapshot<Session>; start(): void; pause(reason?: string | undefined): Promise<void>; resume(): void; reconnectNow(): void; stop(): Promise<CleanupRecord> }`
- `ConnectionSupervisorEvent :: { readonly kind: "state"; readonly supervisorId: string; readonly previous: ConnectionSupervisorState; readonly state: ConnectionSupervisorState; readonly attempt: number; readonly connectionGeneration: string | null; readonly timestamp: number; readonly delayMs: number | null; readonly gateDecision: ConnectionGateDecision | null; readonly error: BleError | null; readonly session: Session | null; readonly cleanup?: CleanupRecord | undefined }`
- `ConnectionSupervisorOptions :: { readonly connection?: Omit<ConnectOptions, "signal"> | undefined; readonly retry: RetryPolicy; readonly gate?: ConnectionGate | undefined; readonly configure?: ((connection: BleConnection) => Promise<Session>) | undefined; readonly disposeSession?: ((session: Session) => Promise<void>) | undefined; readonly resetBackoffAfterConnectedMs?: number | undefined; readonly now?: (() => number) | undefined; readonly random?: (() => number) | undefined; readonly setTimeout?: ((callback: () => void, delayMs: number) => unknown) | undefined; readonly clearTimeout?: ((handle: unknown) => void) | undefined }`
- `ConnectionSupervisorSnapshot :: { readonly supervisorId: string; readonly state: ConnectionSupervisorState; readonly attempt: number; readonly connectionGeneration: string | null; readonly session: Session | null; readonly lastError: BleError | null; readonly lastDisconnect: BleConnectionEvent | null }`
- `ConnectionSupervisorState :: "connecting" | "connected" | "disconnecting" | "idle" | "stopped" | "waiting-for-gate" | "configuring" | "backoff" | "cleanup-failed"`
- `ContinuationLinkConfiguration :: { readonly mtu: { readonly requested: number; readonly timeoutMs: number; readonly onUnsupported: "continue" | "fail"; } }`
- `ContinuationRecordingBatch :: { readonly token: string | null; readonly records: readonly { readonly ordinal: number; readonly metadata: ContinuationRecordingMetadata; readonly record: WireDrainRecord | { readonly t: "consumer-registration"; readonly consumer: string; readonly ordinal: number; }; }[]; readonly bytes: number; readonly more: boolean }`
- `ContinuationRecordingCollectionDiagnostic :: ContinuationRecordingDiagnosticMarker | (ContinuationRecordingFailure & { readonly persisted: boolean; readonly persistenceFailure?: ContinuationRecordingFailure | undefined; readonly knownRecordedLoss?: { readonly items: number; readonly bytes?: number | undefined; } | undefined; readonly retainedSummary?: ContinuationRecordingDiagnosticMarker | undefined; readonly pendingRecordedLoss?: { readonly items: number; readonly bytes?: number | undefined; readonly persisted: boolean; } | undefined; })`
- `ContinuationRecordingConfiguration :: { readonly id: string; readonly maxBytes: number; readonly maxRecords: number }`
- `ContinuationRecordingController :: { status(id: string): Promise<ContinuationRecordingStatus>; prepare(id: string, options: ContinuationRecordingPrepareOptions): Promise<ContinuationRecordingBatch>; prepareOrdered?: ((id: string, options: ContinuationRecordingPrepareOptions) => Promise<OrderedRecordingBatch>) | undefined; acknowledge(id: string, token: string): Promise<{ readonly token: string; readonly acknowledged: true; readonly records: number; }>; stop(id: string): Promise<ContinuationRecordingStatus & { readonly radioRelease: "not-requested"; }>; stopOrdered?: ((id: string) => Promise<OrderedRecordingHostStopResult>) | undefined; contextOrdered?: ((id: string) => Promise<OrderedRecordingContext>) | undefined; clear(id: string): Promise<{ readonly cleared: true; readonly records: number; }> }`
- `ContinuationRecordingDiagnosticMarker :: { readonly kind: "storage.diagnostic-oversized" | "storage.diagnostic-unreadable"; readonly detail: string; readonly operation: "status"; readonly persisted: true; readonly payloadBytes: number; readonly source: "occurrence" | "collectionSummary" }`
- `ContinuationRecordingFailure :: { readonly kind: string; readonly detail: string; readonly operation: string; readonly sqliteExtendedCode: number | null; readonly sqliteCode: string | null }`
- `ContinuationRecordingMetadata :: { readonly session: { readonly peerId: string; readonly sessionId: string; readonly backendInstanceId: string; readonly sessionStartedAtUnixNs: string; readonly sessionEpoch: string; }; readonly consumer: { readonly consumer: string; readonly peerId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly selector: BackgroundContinuationResubscribeSelector; } | null }`
- `ContinuationRecordingPrepareOptions :: { readonly maxItems: number; readonly maxBytes: number }`
- `ContinuationRecordingRuntimeDiagnostic :: (ContinuationRecordingFailure & { readonly persisted: true; }) | ContinuationRecordingDiagnosticMarker`
- `ContinuationRecordingStatus :: { readonly recordingId: string; readonly phase: "stopped" | "recording" | "capacity-reached"; readonly accepting: boolean; readonly records: number; readonly bytes: number; readonly lostRecords: number; readonly maxBytes: number; readonly maxRecords: number; readonly encrypted: false; readonly orderedOwner?: OrderedRecordingOwnerStatus | undefined; readonly runtimeFailure: (ContinuationRecordingFailure & { readonly persisted: false; }) | null; readonly runtimeDiagnostic?: ContinuationRecordingRuntimeDiagnostic | undefined; readonly collectionFailure: (ContinuationRecordingFailure & { readonly persisted: boolean; readonly persistenceFailure?: ContinuationRecordingFailure | undefined; readonly knownRecordedLoss?: { readonly items: number; readonly bytes?: number | undefined; } | undefined; }) | null; readonly collectionDiagnostic?: ContinuationRecordingCollectionDiagnostic | undefined }`
- `ContinuationSetupResponse :: { readonly subscriptionIndex: number; readonly prefix: Readonly<Uint8Array<ArrayBufferLike>>; readonly minLength: number; readonly maxLength: number; readonly status: { readonly offset: number; readonly accepted: readonly number[]; }; readonly trailing?: { readonly offset: number; readonly accepted: readonly number[]; } | undefined }`
- `ContinuationSetupStep :: { readonly selector: BackgroundContinuationResubscribeSelector; readonly value: Readonly<Uint8Array<ArrayBufferLike>>; readonly timeoutMs: number; readonly response?: ContinuationSetupResponse | undefined }`
- `CustomStreamBudget :: { readonly itemCapacity: number; readonly byteCapacity: number; readonly reservedControlCapacity?: number | undefined; readonly overflowPolicy?: PublicStreamOverflowPolicy | undefined }`
- `DescriptorWriteOptions :: { readonly response?: "required" | "automatic" | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `DiagnosticsOptions :: { readonly traceMaximumRecords?: number | undefined; readonly traceMaximumBytes?: number | undefined; readonly maximumValueBytes?: number | undefined }`
- `DiscoveryEvent :: { readonly kind: "observed"; readonly peer: BlePeer; } | { readonly kind: "lost"; readonly peer: BlePeer; readonly lastObservedAt: number; readonly derivedAt: number; readonly reason: "observation-timeout"; } | { readonly kind: "presence-tracking-overflow"; readonly guarantee: "reportLostAfterMs-completeness"; readonly droppedEntries: number; readonly droppedBytes: number; }`
- `DiscoveryLossCountersV1 :: { readonly droppedItems: number; readonly droppedBytes: number; readonly replacedItems: number }`
- `FeatureId :: '${Namespace}:${Name}'`
- `FindOptions :: { readonly query?: ScanQuery | undefined; readonly select?: "first" | ((peer: BlePeer) => boolean) | undefined; readonly duplicates?: "coalesced" | "all" | undefined; readonly delivery?: StreamPolicy | undefined; readonly platform?: ScanPlatformOptions | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `GattAccessRequirements :: { readonly read: "unknown" | "none" | "encrypted" | "authenticated" | "authorized"; readonly write: "unknown" | "none" | "encrypted" | "authenticated" | "authorized" }`
- `GattAcquiredNotifications :: { readonly mtuBytes: number; readonly values: PublicBoundedAsyncStream<GattValueEvent>; close(): Promise<CleanupRecord> }`
- `GattAcquiredWriter :: { readonly mtuBytes: number; write(value: Uint8Array<ArrayBufferLike>, options?: OperationOptions | undefined): Promise<PortableWriteReceipt>; close(): Promise<CleanupRecord> }`
- `GattCharacteristic :: { readonly uuid: string; readonly occurrence: number; readonly service: GattService; readonly properties: GattCharacteristicProperties; readonly access: GattAccessRequirements; readonly descriptors: readonly GattDescriptor[]; read(options?: OperationOptions | undefined): Promise<Uint8Array<ArrayBufferLike>>; readReceipt(options?: OperationOptions | undefined): Promise<PortableReadReceipt>; write(value: Uint8Array<ArrayBufferLike>, options?: GattWriteOptions | undefined): Promise<PortableWriteReceipt>; writeWhenReady(value: Uint8Array<ArrayBufferLike>, options?: OperationOptions | undefined): Promise<PortableWriteReceipt>; acquireWrite(options?: OperationOptions | undefined): Promise<GattAcquiredWriter>; acquireNotifications(options?: (OperationOptions & { readonly stream?: StreamPolicy | undefined; }) | undefined): Promise<GattAcquiredNotifications>; writeLong(value: Uint8Array<ArrayBufferLike>, options?: LongWriteOptions | undefined): Promise<PortableLongWriteReceipt>; subscribe(options?: GattSubscribeOptions | undefined): Promise<GattSubscription>; subscribeRecorded(options: GattRecordedSubscribeOptions): Promise<GattRecordedSubscription>; withSubscription<T>(options: GattSubscribeOptions, action: (subscription: GattSubscription) => Promise<T>): Promise<T>; descriptor(uuid: UuidInput, selector?: OccurrenceSelector | undefined): GattDescriptor }`
- `GattCharacteristicProperties :: { readonly broadcast: boolean; readonly read: boolean; readonly writeWithResponse: boolean; readonly writeWithoutResponse: boolean; readonly authenticatedSignedWrites: boolean; readonly notify: boolean; readonly indicate: boolean; readonly extendedProperties: boolean; readonly reliableWrite: boolean; readonly writableAuxiliaries: boolean; readonly availability: GattCharacteristicPropertyAvailability }`
- `GattDatabase :: { readonly generation: string; readonly services: readonly GattService[]; readonly changed: PublicBoundedAsyncStream<GattDatabaseChangedEvent>; service(uuid: UuidInput, selector?: OccurrenceSelector | undefined): GattService; servicesByUuid(uuid: UuidInput): readonly GattService[]; characteristic(serviceUuid: UuidInput, characteristicUuid: UuidInput, selector?: GattPathSelector | undefined): GattCharacteristic; snapshot(): GattDatabaseSnapshot; reserveOrderedRecordingStart?: (() => GattOrderedRecordingStart) | undefined; reserveOrderedRecordingMarker?: ((recordingId: string) => GattOrderedMarkerWrite) | undefined; reserveOrderedRecordingReclaim?: ((handle: OrderedRecordingRecoveryHandle) => GattOrderedRecordingReclaim) | undefined; subscribeOrdered?: ((members: readonly GattOrderedMember[], options?: (OperationOptions & { readonly stream?: StreamPolicy | undefined; }) | undefined) => Promise<GattOrderedSetup>) | undefined }`
- `GattDatabaseChangedEvent :: { readonly previousGeneration: string; readonly reason: "service-changed" | "reconnect" | "backend-reset" | "manual-rediscovery"; readonly affectedHandleRange: { readonly start: number; readonly end: number; } | null }`
- `GattDatabaseSnapshot :: { readonly generation: string; readonly services: readonly GattService[]; readonly characteristics: readonly GattCharacteristic[]; readonly descriptors: readonly GattDescriptor[] }`
- `GattDescriptor :: { readonly uuid: string; readonly occurrence: number; readonly characteristic: GattCharacteristic; readonly properties: GattDescriptorProperties; read(options?: OperationOptions | undefined): Promise<Uint8Array<ArrayBufferLike>>; write(value: Uint8Array<ArrayBufferLike>, options?: DescriptorWriteOptions | undefined): Promise<PortableWriteReceipt> }`
- `GattLongWriteReceipt :: PortableLongWriteNotPlannedReceipt | PortableLongWritePlannedReceipt`
- `GattOrderedCleanup :: Omit<OrderedNotificationCleanup, "group" | "members" | "discarded"> & { readonly group: CleanupRecord; readonly members: readonly { readonly memberId: string; readonly cleanup: CleanupRecord; }[]; readonly discarded?: { readonly values: string; readonly bytes: string; readonly controls: string; readonly uncertainTail: boolean; readonly terminal?: GattOrderedItem | null | undefined; readonly losses?: readonly { readonly kind: "loss"; readonly scope: GattOrderedLossScope; readonly reason: "overflow" | "source-loss" | "control-loss"; readonly lostValues: string | null; readonly lostBytes: string | null; readonly lostSourceRecords: string | null; }[] | undefined; readonly markers?: readonly { readonly kind: "marker"; readonly collectionId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly sourceMembership?: GattOrderedSourceMembership | null | undefined; readonly markerId: string; readonly ordinal: string; }[] | undefined; readonly failureObservations?: readonly { readonly kind: "failure-observation"; readonly failure: NormalizedBleError | null; readonly sourceRejection: GattOrderedSourceRejection | null; readonly sourceFailureMember: GattOrderedSourceMembership | null; readonly rejectedLoss: GattOrderedRejectedLoss | null; readonly tailUncertain: boolean; }[] | undefined; readonly failureObservationsOmitted?: readonly { readonly kind: "failure-observations-omitted"; readonly count: string | null; }[] | undefined; readonly trustedValues?: readonly { readonly memberId: string; readonly ordinal: string; readonly sourceMembership: GattOrderedSourceMembership; readonly bytes: string; }[] | undefined; } | undefined; }`
- `GattOrderedItem :: { readonly kind: "value"; readonly collectionId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly memberId: string; readonly ordinal: string; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly sourceMembership?: GattOrderedSourceMembership | null | undefined; readonly value: Uint8Array<ArrayBufferLike>; readonly delivery: NotificationDelivery; readonly provenance: NotificationProvenance; readonly receipt?: NotificationReceipt | undefined; } | { readonly kind: "loss"; readonly scope: GattOrderedLossScope; readonly reason: "overflow" | "source-loss" | "control-loss"; readonly lostValues: string | null; readonly lostBytes: string | null; readonly lostSourceRecords: string | null; } | { readonly kind: "marker"; readonly collectionId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly sourceMembership?: GattOrderedSourceMembership | null | undefined; readonly markerId: string; readonly ordinal: string; } | { readonly kind: "failure-observation"; readonly failure: NormalizedBleError | null; readonly sourceRejection: GattOrderedSourceRejection | null; readonly sourceFailureMember: GattOrderedSourceMembership | null; readonly rejectedLoss: GattOrderedRejectedLoss | null; readonly tailUncertain: boolean; } | { readonly kind: "failure-observations-omitted"; readonly count: string | null; } | { readonly kind: "terminal"; readonly reason: "service-changed" | "overflow" | "closed" | "source-failed" | "owner-released" | "connection-lost" | "host-reset" | "operation-aborted" | "operation-timed-out" | "ordinal-exhausted"; readonly uncertainTail: boolean; readonly error?: NormalizedBleError | null | undefined; readonly secondaryError?: NormalizedBleError | null | undefined; readonly additionalFailureCount?: string | undefined; readonly failureCountOverflowed?: boolean | undefined; readonly failureObservationsOmitted?: boolean | undefined; readonly fenceError?: NormalizedBleError | null | undefined; readonly rejectedValues?: string | null | undefined; readonly rejectedLoss?: GattOrderedRejectedLoss | null | undefined; readonly sourceRejection?: GattOrderedSourceRejection | null | undefined; readonly sourceFailureMember?: GattOrderedSourceMembership | null | undefined; }`
- `GattOrderedLossScope :: { readonly kind: "member"; readonly memberId: string; } | { readonly kind: "group"; } | { readonly kind: "unknown"; }`
- `GattOrderedMarkerWrite :: { start(target: GattCharacteristic, value: Readonly<Uint8Array<ArrayBufferLike>>, mode: "with-response" | "without-response", options?: OperationOptions | undefined): Promise<GattOrderedMarkerWriteStatus>; status(): Promise<GattOrderedMarkerWriteStatus | { readonly state: "retired" | "idle"; }>; cancel(): Promise<GattOrderedMarkerWriteStatus | { readonly state: "retired" | "idle"; }>; forget(): Promise<void> }`
- `GattOrderedMarkerWritePhase :: { readonly state: "initiating"; } | { readonly state: "started" | "not-started" | "settled"; readonly error: NormalizedBleError | null; }`
- `GattOrderedMarkerWriteStatus :: { readonly state: "pending"; } | { readonly state: "not-admitted"; readonly error: NormalizedBleError | null; } | { readonly state: "rejected"; readonly error: NormalizedBleError; } | { readonly state: "admitted"; readonly ordinal: string; readonly write: GattOrderedMarkerWritePhase; }`
- `GattOrderedMember :: { readonly memberId: string; readonly characteristic: GattCharacteristic; readonly delivery?: NonNullable<"prefer-notification" | "prefer-indication" | "require-notification" | "require-indication" | undefined> | undefined }`
- `GattOrderedRecordingFailure :: { readonly code: string; readonly domain: string; readonly operation: string; readonly detail: string | null; readonly platformDomain: string | null; readonly platformCode: string | null; readonly platformMessage: string | null; readonly platformMetadata: Readonly<Record<string, GattOrderedRecordingFailureValue>>; readonly platformMetadataEntries?: readonly PlatformMetadataEntry[] | undefined; readonly platformCleanup?: readonly GattOrderedRecordingPlatformDetail[] | undefined; readonly platformCleanupFailures?: readonly GattOrderedRecordingFailure[] | undefined }`
- `GattOrderedRecordingFailureValue :: { readonly kind: "int" | "text"; readonly value: string; } | { readonly kind: "bool"; readonly value: boolean; }`
- `GattOrderedRecordingPlatformDetail :: { readonly domain: string; readonly code: string; readonly message: string | null; readonly metadata: Readonly<Record<string, GattOrderedRecordingFailureValue>>; readonly metadataEntries?: readonly PlatformMetadataEntry[] | undefined; readonly cleanup?: readonly GattOrderedRecordingPlatformDetail[] | undefined; readonly cleanupFailures?: readonly GattOrderedRecordingFailure[] | undefined }`
- `GattOrderedRecordingReclaim :: { start(): Promise<GattOrderedRecordingReclaimStatus>; status(): Promise<GattOrderedRecordingReclaimStatus>; commit(): Promise<GattOrderedRecordingReclaimReceipt>; cancel(): Promise<GattOrderedRecordingReclaimStatus>; release(): Promise<GattOrderedRecordingReclaimReceipt>; retire(): Promise<void> }`
- `GattOrderedRecordingReclaimReceipt :: Omit<OrderedRecordingReclaimReceipt, "error"> & { readonly error: NormalizedBleError | null; }`
- `GattOrderedRecordingReclaimStatus :: GattOrderedRecordingReclaimReceipt | { readonly state: "not-reserved"; readonly error: NormalizedBleError; } | { readonly state: "retired" | "idle" | "cancelled" | "retiring"; }`
- `GattOrderedRecordingStart :: { start(members: readonly GattOrderedMember[], options: OperationOptions & { readonly recording: ContinuationRecordingConfiguration; readonly stream?: StreamPolicy | undefined; }): Promise<GattOrderedRecordingStartResult>; status(): Promise<{ readonly state: "unknown" | "pending" | "failed" | "retired"; } | { readonly state: "result"; readonly result: GattOrderedRecordingStartResult; }>; retire(): Promise<void>; recoveryHandle?: (() => OrderedRecordingRecoveryHandle) | undefined; reserveMarkerWrite?: (() => GattOrderedMarkerWrite) | undefined }`
- `GattOrderedRecordingStartReceipt :: { readonly version: 1 | 2; readonly recordingId: string; readonly collectionId: string; readonly state: "active" | "failed" | "setup-failed"; readonly sourceGeneration: GattOrderedSourceGeneration | null; readonly members: readonly { readonly memberId: string; readonly acquisition: "not-started" | "acquired" | "indeterminate"; readonly delivery: NotificationDelivery; readonly cleanupReleased: boolean; readonly cleanupError: GattOrderedRecordingFailure | null; }[]; readonly setupFailure: GattOrderedRecordingFailure | null; readonly fenceFailure: GattOrderedRecordingFailure | null; readonly error: GattOrderedRecordingStopFailure | null; readonly inspectionError: GattOrderedRecordingStopFailure | null; readonly driverError: GattOrderedRecordingStopFailure | null }`
- `GattOrderedRecordingStartResult :: { readonly kind: "started"; readonly receipt: GattOrderedRecordingStartReceipt; } | { readonly kind: "owner-failed"; readonly recordingId: string; readonly collectionId: string; readonly error: GattOrderedRecordingStopFailure; } | { readonly kind: "prepare-failed"; readonly leaseCleanup?: CleanupRecord | { readonly state: "pending"; } | undefined; readonly receipt: { readonly version: 1 | 2; readonly state: "prepare-failed"; readonly recordingId: string; readonly sourceStarted: false; readonly journalEffect: "unknown" | "none"; readonly error: GattOrderedRecordingStopFailure; }; }`
- `GattOrderedRecordingStopFailure :: { readonly kind: "source"; readonly source: GattOrderedRecordingFailure; } | { readonly kind: "storage"; readonly storage: GattOrderedRecordingStorageFailure; } | { readonly kind: "storage-cleanup"; readonly storage: GattOrderedRecordingStorageFailure; readonly source: GattOrderedRecordingFailure; } | { readonly kind: "invalid-delivery" | "invalid-identity" | "worker-failed" | "missing-terminal" | "entropy-unavailable" | "receipt-retired" | "recording-not-accepting"; }`
- `GattOrderedRecordingStorageFailure :: { readonly kind: string; readonly detail: string; readonly operation: string; readonly sqliteExtendedCode: number | null; readonly sqliteCode: string | null }`
- `GattOrderedRejectedLoss :: { readonly scope: GattOrderedLossScope; readonly unit: "values" | "source-records"; readonly count: string | null; readonly bytes: string | null }`
- `GattOrderedSetup :: { readonly state: "ready"; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly members: readonly { readonly memberId: string; readonly requestedDelivery: "prefer-notification" | "prefer-indication" | "require-notification" | "require-indication"; readonly effectiveDelivery: NotificationDelivery; }[]; readonly stream: GattOrderedStream; } | { readonly state: "failed"; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly error: NormalizedBleError; readonly members: readonly { readonly memberId: string; readonly acquisition: "not-started" | "acquired" | "indeterminate"; }[]; readonly observations: readonly ({ readonly kind: "value"; readonly collectionId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly memberId: string; readonly ordinal: string; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly sourceMembership?: GattOrderedSourceMembership | null | undefined; readonly value: Uint8Array<ArrayBufferLike>; readonly delivery: NotificationDelivery; readonly provenance: NotificationProvenance; readonly receipt?: NotificationReceipt | undefined; } | { readonly kind: "loss"; readonly scope: GattOrderedLossScope; readonly reason: "overflow" | "source-loss" | "control-loss"; readonly lostValues: string | null; readonly lostBytes: string | null; readonly lostSourceRecords: string | null; } | { readonly kind: "marker"; readonly collectionId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly sourceGeneration?: GattOrderedSourceGeneration | null | undefined; readonly sourceMembership?: GattOrderedSourceMembership | null | undefined; readonly markerId: string; readonly ordinal: string; } | { readonly kind: "failure-observation"; readonly failure: NormalizedBleError | null; readonly sourceRejection: GattOrderedSourceRejection | null; readonly sourceFailureMember: GattOrderedSourceMembership | null; readonly rejectedLoss: GattOrderedRejectedLoss | null; readonly tailUncertain: boolean; } | { readonly kind: "failure-observations-omitted"; readonly count: string | null; })[]; readonly uncertainTail: boolean; readonly cleanup: GattOrderedCleanup; readonly stream: GattOrderedStream; readonly close: () => Promise<GattOrderedCleanup>; }`
- `GattOrderedSourceGeneration :: { readonly kind: "counter" | "opaque"; readonly value: string }`
- `GattOrderedSourceMembership :: { readonly member: string; readonly epoch: string }`
- `GattOrderedSourceRejection :: { readonly kind: "value"; readonly bytes: string; } | { readonly kind: "loss"; readonly skippedRecords: string; } | { readonly kind: "fence"; readonly membership: GattOrderedSourceMembership; } | { readonly kind: "barrier"; readonly id: string; } | { readonly kind: "marker"; readonly markerId: string; } | { readonly kind: "ordinal-exhausted"; readonly bytes: string; }`
- `GattOrderedStream :: { readonly limits: { readonly itemCapacity: number; readonly byteCapacity: number; readonly reservedControlCapacity: number; }; increaseByteCapacity?: ((maxBytes: number) => Promise<OrderedByteCapacityChange>) | undefined; close(): Promise<GattOrderedCleanup>; discard(): Promise<GattOrderedCleanup>; reserveMarkerWrite?: (() => GattOrderedMarkerWrite) | undefined; [Symbol.asyncIterator](): AsyncIterator<GattOrderedItem, undefined, undefined> }`
- `GattPathSelector :: { readonly serviceOccurrence?: number | undefined; readonly characteristicOccurrence?: number | undefined }`
- `GattReadProvenance :: "read-or-notification" | "read-response"`
- `GattReadReceipt :: { readonly value: Uint8Array<ArrayBufferLike>; readonly provenance: "read-or-notification" | "read-response" }`
- `GattRecordedSubscribeOptions :: { readonly delivery?: "prefer-notification" | "prefer-indication" | "require-notification" | "require-indication" | undefined; readonly recording: ContinuationRecordingConfiguration; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `GattRecordedSubscription :: { readonly subscriptionId: string; readonly recordingId: string; readonly changed: PublicBoundedAsyncStream<{ readonly recordingId: string; }>; readonly requestedDelivery: "prefer-notification" | "prefer-indication" | "require-notification" | "require-indication" | undefined; readonly effectiveDelivery: GattDelivery; remove(): Promise<CleanupRecord> }`
- `GattService :: { readonly uuid: string; readonly occurrence: number; readonly primary: boolean | null; readonly includedServices: readonly GattServiceReference[] | null; readonly restriction?: GattServiceRestriction | undefined; readonly characteristics: readonly GattCharacteristic[]; characteristic(uuid: UuidInput, selector?: OccurrenceSelector | undefined): GattCharacteristic; characteristicsByUuid(uuid: UuidInput): readonly GattCharacteristic[] }`
- `GattServiceReference :: { readonly uuid: string; readonly occurrence: number }`
- `GattSubscribeOptions :: { readonly delivery?: "prefer-notification" | "prefer-indication" | "require-notification" | "require-indication" | undefined; readonly stream?: StreamPolicy | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `GattSubscription :: { readonly requestedDelivery: "prefer-notification" | "prefer-indication" | "require-notification" | "require-indication" | undefined; readonly effectiveDelivery: GattDelivery; readonly values: GattValueStream; remove(): Promise<CleanupRecord> }`
- `GattSubscriptionValue :: { readonly sourceGeneration?: string | undefined; readonly sourceOrdinal?: string | undefined; readonly provenance?: NotificationProvenance | undefined; readonly value: Uint8Array<ArrayBufferLike>; readonly delivery: GattDelivery; readonly observedAtMonotonicMs: number; readonly sequence: number; readonly receipt?: NotificationReceipt | undefined }`
- `GattValueEvent :: { readonly sourceGeneration?: string | undefined; readonly sourceOrdinal?: string | undefined; readonly provenance?: NotificationProvenance | undefined; readonly value: Uint8Array<ArrayBufferLike>; readonly delivery: GattDelivery; readonly observedAtMonotonicMs: number; readonly sequence: number; readonly receipt?: NotificationReceipt | undefined }`
- `GattValueStream :: { readonly limits: PublicStreamLimits; readonly overflowPolicy: PublicStreamOverflowPolicy; close(): Promise<CleanupRecord>; [Symbol.asyncIterator](): PublicBoundedAsyncStreamIterator<GattValueEvent> }`
- `GattWriteOptions :: { readonly response?: "required" | "not-required" | "automatic" | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `GattWriteReceipt :: { readonly terminal: PortableOperationTerminalRecord; readonly commitState: "unknown" | "confirmed" }`
- `KnownPeerQuery :: { readonly sources?: readonly PeerSource[] | undefined; readonly services?: readonly (string | number)[] | undefined; readonly references?: readonly PeerReference[] | undefined; readonly includeUnavailable?: boolean | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `LongWriteOptions :: { readonly chunkSize?: number | undefined; readonly response?: "required" | "not-required" | "automatic" | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `LossAwareDiscoveryEventV1 :: DiscoveryEvent | PublicStreamSourceLossNotice | PublicStreamPeerSourceLossNotice | { readonly kind: "stream-loss"; readonly upstream: DiscoveryLossCountersV1; readonly subscriber: DiscoveryLossCountersV1; }`
- `ManufacturerDataPattern :: { readonly companyId: number; readonly dataPrefix?: Readonly<Uint8Array<ArrayBufferLike>> | undefined; readonly mask?: Readonly<Uint8Array<ArrayBufferLike>> | undefined }`
- `MaximumWriteLengthObservation :: { readonly state: BleControlObservationState; readonly mode: WriteMode; readonly maximumWriteLength: number | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `MtuNegotiation :: { readonly state: MtuNegotiationState; readonly requestedMtu: number; readonly observation: MtuObservation | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `MtuNegotiationState :: "unavailable" | "unsupported" | "accepted" | "rejected"`
- `MtuObservation :: { readonly state: BleControlObservationState; readonly attMtu: number | null; readonly payloadBytes: number | null; readonly platformPduBytes: number | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `NormalizedBleError :: { readonly orderedFailure?: OrderedRecordingFailure | undefined; readonly code: "protocol.incompatible" | "protocol.malformed" | "protocol.violation" | "lifecycle.destroyed" | "lifecycle.invalid-state" | "lifecycle.invariant-violation" | "backend.reset" | "adapter.unavailable" | "adapter.powered-off" | "adapter.resetting" | "adapter.selection-required" | "adapter.ambiguous" | "permission.denied" | "permission.restricted" | "permission.not-determined" | "ownership.denied" | "connection.already-owned" | "scan.already-active" | "chooser.busy" | "argument.invalid" | "bytes.invalid" | "bytes.too-large" | "scan.start-failed" | "scan.stop-failed" | "scan.filter-invalid" | "chooser.cancelled" | "chooser.closed" | "chooser.user-activation-required" | "chooser.insecure-context" | "chooser.api-unavailable" | "chooser.optional-service-not-granted" | "chooser.permitted-device-unavailable" | "connection.not-found" | "connection.failed" | "connection.stale" | "connection.lost" | "peer.reference-invalid" | "peer.reference-version-unsupported" | "peer.scope-mismatch" | "peer.not-found" | "operation.aborted" | "operation.timed-out" | "operation.disconnected" | "operation.cancelled-by-destroy" | "operation.reset" | "operation.adapter-unavailable" | "gatt.discovery-required" | "gatt.ambiguous-path" | "gatt.stale-handle" | "gatt.cache-unknown" | "gatt.not-found" | "gatt.property-not-supported" | "gatt.read-failed" | "gatt.write-failed" | "gatt.subscribe-failed" | "gatt.cccd-managed" | "stream.overflow" | "stream.closed" | "stream.quota" | "stream.rate-limited" | "capability.unsupported" | "capability.unavailable" | "capability.limited" | "background.terminated" | "platform.failure" | "platform.security" | "platform.transport"; readonly domain: "platform" | "core" | "scan" | "stream" | "adapter" | "chooser" | "connection" | "gatt" | "capability" | "boundary" | "cleanup" | "restoration" | "ipc"; readonly operation: string; readonly platform: PublicPlatformErrorDetail | null; readonly retryability: "never" | "caller-decides"; readonly commit?: BleCommitUncertainty | null | undefined }`
- `NotificationProvenance :: "unknown" | "notification" | "read-or-notification"`
- `NotificationReceipt :: { readonly receivedAtUtcMs: number; readonly receivedAtMonotonicMs: number; readonly clockId: string; readonly origin: "native" }`
- `ObservationOrigin :: "advertisement" | "device-state"`
- `ObservationSource :: "platform-raw" | "platform-derived" | "core-merged"`
- `OccurrenceSelector :: { readonly occurrence?: number | undefined }`
- `OperationOptions :: { readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `OrderedRecordingBatch :: { readonly token: string | null; readonly records: readonly { readonly ordinal: number; readonly metadata: OrderedRecordingMetadata; readonly record: OrderedRecordingRecord; }[]; readonly bytes: number; readonly more: boolean }`
- `OrderedRecordingContext :: { readonly kind: "ordered-recording"; readonly version: 1 | 2; readonly peerId: string; readonly connectionGeneration: string; readonly databaseGeneration: string; readonly maxItems: number; readonly maxBytes: number; readonly maxControls: number; readonly members: readonly { readonly memberId: string; readonly publicMemberId: string; readonly selector: { readonly serviceUuid: string; readonly serviceOccurrence: string; readonly characteristicUuid: string; readonly characteristicOccurrence: string; }; readonly delivery: "notification" | "indication" | null; readonly preference: "notification" | "indication" | null; }[] }`
- `OrderedRecordingFailure :: { readonly code: string; readonly domain: string; readonly operation: string; readonly detail: string | null; readonly platformDomain: string | null; readonly platformCode: string | null; readonly platformMessage: string | null; readonly platformMetadata: Readonly<Record<string, OrderedRecordingFailureValue>>; readonly platformMetadataEntries?: readonly PlatformMetadataEntry[] | undefined; readonly platformCleanup?: readonly OrderedRecordingPlatformDetail[] | undefined; readonly platformCleanupFailures?: readonly OrderedRecordingFailure[] | undefined }`
- `OrderedRecordingFailureValue :: { readonly kind: "int" | "text"; readonly value: string; } | { readonly kind: "bool"; readonly value: boolean; }`
- `OrderedRecordingLoss :: { readonly scope: OrderedRecordingScope; readonly unit: "values" | "source-records"; readonly count: string | null; readonly bytes: string | null }`
- `OrderedRecordingMembership :: { readonly member: string; readonly epoch: string }`
- `OrderedRecordingMetadata :: { readonly kind: "ordered"; readonly version: 1 | 2 | 3; readonly recordingId: string; readonly peerId: string; readonly collectionId: string; readonly sourceGeneration: { readonly kind: "counter" | "opaque"; readonly value: string; } | null; readonly deliveryId: string | null }`
- `OrderedRecordingOwnerStatus :: { readonly version: 1; readonly producerIncarnation: string; readonly collectionId: string; readonly sourceGeneration: { readonly kind: "counter" | "opaque"; readonly value: string; } | null; readonly state: "live" | "sealed" | "interrupted"; readonly uncertainTail: true | null }`
- `OrderedRecordingReason :: { readonly kind: "setup-failed" | "source-failed" | "host-reset"; readonly failure: OrderedRecordingFailure; } | { readonly kind: "service-changed" | "closed" | "owner-released" | "connection-lost" | "invalidated" | "capacity-exceeded" | "ordinal-invalid" | "source-overflow" | "source-ordinal-exhausted"; }`
- `OrderedRecordingReclaimHandle :: { start(): Promise<OrderedRecordingReclaimStatus<Status>>; status(): Promise<OrderedRecordingReclaimStatus<Status>>; commit(): Promise<Status>; cancel(): Promise<OrderedRecordingReclaimStatus<Status>>; release(): Promise<Status>; retire(): Promise<void> }`
- `OrderedRecordingReclaimReceipt :: { readonly state: "released" | "pending" | "failed" | "retired" | "ready" | "reserved" | "committed" | "releasing" | "release-failed"; readonly error: NormalizedBleError | null; readonly mappingCommitted: boolean }`
- `OrderedRecordingReclaimRefusal :: { readonly state: "not-reserved"; readonly error: NormalizedBleError }`
- `OrderedRecordingReclaimStatus :: Status | OrderedRecordingReclaimRefusal | { readonly state: "retired" | "idle" | "cancelled" | "retiring"; }`
- `OrderedRecordingRecord :: { readonly kind: "value"; readonly ordinal: string; readonly member: string; readonly membership: OrderedRecordingMembership; readonly bytes: Uint8Array<ArrayBufferLike>; readonly delivery: "unknown" | "notification" | "indication"; readonly provenance: "unknown" | "notification" | "read-or-notification"; readonly receipt?: NotificationReceipt | undefined; } | { readonly kind: "marker"; readonly markerId: string; readonly ordinal: string; } | ({ readonly kind: "loss"; } & OrderedRecordingLoss) | { readonly kind: "failure-observation"; readonly failure: OrderedRecordingFailure | null; readonly sourceRejection: OrderedRecordingRejection | null; readonly sourceFailureMember: OrderedRecordingMembership | null; readonly rejectedLoss: OrderedRecordingLoss | null; readonly tailUncertain: boolean; } | { readonly kind: "failure-observations-omitted"; readonly count: string | null; } | { readonly kind: "terminal"; readonly reason: OrderedRecordingReason; readonly tailUncertain: boolean; } | { readonly kind: "terminal"; readonly reason: OrderedRecordingReason; readonly tailUncertain: boolean; readonly rejectedValues: string | null; readonly rejectedLoss: OrderedRecordingLoss | null; readonly sourceRejection: OrderedRecordingRejection | null; readonly sourceFailureMember: OrderedRecordingMembership | null; readonly secondaryFailure: OrderedRecordingFailure | null; readonly additionalFailureCount: string; readonly failureSummaryVersion?: 1 | undefined; readonly failureCountOverflowed?: boolean | undefined; readonly failureObservationsOmitted?: boolean | undefined; } | { readonly kind: "setup-terminal"; readonly sourceCreated: false; readonly tailUncertain: false; readonly failure: OrderedRecordingFailure; readonly setupFailure: OrderedRecordingFailure | null; readonly fenceFailure: OrderedRecordingFailure | null; readonly members: readonly { readonly member: string; readonly acquisition: "not-started" | "acquired" | "indeterminate"; readonly delivery: "unknown" | "notification" | "indication"; readonly cleanupReleased: boolean; readonly cleanupError: OrderedRecordingFailure | null; }[]; }`
- `OrderedRecordingRecoveryHandle :: { readonly kind: "ordered-recording-recovery" }`
- `OrderedRecordingRejection :: { readonly kind: "value" | "ordinal-exhausted"; readonly bytes: string; } | { readonly kind: "loss"; readonly skippedRecords: string; } | { readonly kind: "fence"; readonly membership: OrderedRecordingMembership; } | { readonly kind: "barrier"; readonly id: string; } | { readonly kind: "marker"; readonly markerId: string; }`
- `OrderedRecordingScope :: { readonly kind: "member"; readonly member: string; } | { readonly kind: "unknown" | "group"; }`
- `OrderedRecordingStopFailure :: { readonly kind: "source"; readonly source: OrderedRecordingFailure; } | { readonly kind: "storage"; readonly storage: ContinuationRecordingFailure; } | { readonly kind: "storage-cleanup"; readonly storage: ContinuationRecordingFailure; readonly source: OrderedRecordingFailure; } | { readonly kind: "invalid-delivery" | "invalid-identity" | "worker-failed" | "missing-terminal" | "entropy-unavailable" | "receipt-retired" | "recording-not-accepting"; }`
- `OrderedRecordingStopReceipt :: { readonly version: 1 | 2; readonly state: "interrupted" | "finished" | "waiting-capacity" | "waiting-source" | "waiting-drain"; readonly error: null; } | { readonly version: 1 | 2; readonly state: "failed"; readonly error: OrderedRecordingStopFailure; }`
- `PairCancelResult :: { readonly outcome: "cancelled"; } | { readonly outcome: "not-pairing"; } | { readonly outcome: "paired"; } | { readonly outcome: "rejected"; readonly reason: string | null; }`
- `PairOptions :: { readonly transport?: "le" | "auto" | undefined; readonly protection?: "encrypted" | "authenticated" | "system-default" | undefined; readonly ceremony?: PairingAgent | "system" | undefined; readonly secureConnections?: "require" | "prefer" | "disallow" | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `PairResult :: { readonly outcome: "paired"; readonly state: PeerSecurityState; } | { readonly outcome: "already-paired"; readonly state: PeerSecurityState; } | { readonly outcome: "repaired"; readonly state: PeerSecurityState; } | { readonly outcome: "rejected"; readonly reason: string | null; } | { readonly outcome: "cancelled"; }`
- `PairingAgent :: { onChallenge(challenge: PairingChallenge): Promise<PairingResponse> }`
- `PairingChallenge :: { readonly kind: "confirm"; readonly peer: BlePeer; readonly challengeId: string; readonly deadlineMonotonicMs: number; } | { readonly kind: "confirm-passkey"; readonly peer: BlePeer; readonly challengeId: string; readonly passkey: number; readonly deadlineMonotonicMs: number; } | { readonly kind: "display-passkey"; readonly peer: BlePeer; readonly challengeId: string; readonly passkey: number; readonly deadlineMonotonicMs: number; } | { readonly kind: "provide-pin"; readonly peer: BlePeer; readonly challengeId: string; readonly deadlineMonotonicMs: number; } | { readonly kind: "provide-passkey"; readonly peer: BlePeer; readonly challengeId: string; readonly deadlineMonotonicMs: number; }`
- `PairingResponse :: { readonly kind: "confirm"; readonly confirmed: boolean; } | { readonly kind: "confirm-passkey"; readonly confirmed: boolean; } | { readonly kind: "display-passkey"; readonly acknowledged: boolean; } | { readonly kind: "provide-pin"; readonly pin: string; } | { readonly kind: "provide-passkey"; readonly passkey: string; }`
- `PeerDirectoryRecord :: { readonly reference: PeerReference; readonly peer: BlePeer; readonly source: PeerSource; readonly state: BlePeerState; readonly services?: readonly string[] | undefined; readonly clockScope?: string | undefined }`
- `PeerReference :: { readonly version: 1; readonly backendId: string; readonly scope: PeerReferenceScope; readonly opaqueId: string }`
- `PeerReferenceScope :: "system" | "application" | "origin"`
- `PeerSecurityEvent :: { readonly kind: "state"; readonly peerId: string; readonly sequence: number; readonly state: PeerSecurityState }`
- `PeerSecurityState :: { readonly bond: SecurityBondState; readonly encryption: SecurityEncryptionState; readonly authentication: SecurityAuthenticationState; readonly secureConnections: SecureConnectionsState; readonly pairingPossible: boolean | null; readonly measuredAtMonotonicMs: number; readonly limitations: readonly Limitation[] }`
- `PeerSource :: "scan-observed" | "app-reference" | "system-connected" | "system-bonded" | "origin-authorized" | "restored" | "backend-cache"`
- `PhyObservation :: { readonly state: BleControlObservationState; readonly tx: BlePhy | null; readonly rx: BlePhy | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `PhyPreference :: { readonly tx?: BlePhy | undefined; readonly rx?: BlePhy | undefined }`
- `PhyUpdateResult :: { readonly state: "unavailable" | "unsupported" | "accepted" | "rejected"; readonly requested: Readonly<{ readonly tx?: BlePhy | undefined; readonly rx?: BlePhy | undefined; }>; readonly observation: PhyObservation | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `PublicBoundedAsyncStream :: { readonly limits: PublicStreamLimits; readonly overflowPolicy: PublicStreamOverflowPolicy; close(): Promise<CleanupRecord>; [Symbol.asyncIterator](): PublicBoundedAsyncStreamIterator<Value> }`
- `PublicBoundedAsyncStreamIterator :: { readonly return: () => Promise<IteratorResult<PublicStreamItem<Value>, undefined>>; [Symbol.asyncIterator](): PublicBoundedAsyncStreamIterator<Value>; next(...[value]: [] | [undefined]): Promise<IteratorResult<PublicStreamItem<Value>, undefined>>; throw?: ((e?: any) => Promise<IteratorResult<PublicStreamItem<Value>, undefined>>) | undefined }`
- `PublicPlatformErrorDetail :: { readonly domain: string; readonly code: string; readonly safeMessage: string; readonly metadata: PublicSerializableRecord; readonly metadataEntries?: readonly PlatformMetadataEntry[] | undefined }`
- `PublicScanObservation :: { readonly peer: BlePeer; readonly observedAtMonotonicMs: number | null; readonly sourceTimestamp?: AdvertisementField<PublicSourceTimestamp> | undefined; readonly rawAdvertisement?: AdvertisementField<Readonly<Uint8Array<ArrayBufferLike>>> | undefined; readonly provenance?: ObservationSource | undefined; readonly origin?: ObservationOrigin | undefined; readonly peerReference?: PeerReference | undefined; readonly address?: NormalizedObservationAddress | undefined; readonly localName: string | null; readonly rssi: number | null; readonly connectable: boolean | null; readonly serviceUuids: readonly string[] | null; readonly manufacturerData: readonly { readonly companyId: number; readonly data: Uint8Array<ArrayBufferLike>; }[] | null; readonly serviceData: readonly { readonly service: string; readonly data: Uint8Array<ArrayBufferLike>; }[] | null }`
- `PublicSerializableRecord :: { }`
- `PublicSerializableValue :: string | number | boolean | PublicSerializableRecord | Uint8Array<ArrayBufferLike> | readonly PublicSerializableValue[] | null`
- `PublicSourceTimestamp :: { readonly monotonicMs: number; readonly origin: "backend" | "platform"; readonly clockScope?: string | undefined }`
- `PublicStreamItem :: PublicStreamValue<Value> | PublicStreamOverflowNotice | PublicStreamTerminalNotice`
- `PublicStreamLimits :: { readonly itemCapacity: number; readonly byteCapacity: number; readonly reservedControlCapacity: number }`
- `PublicStreamOverflowNotice :: { readonly kind: "overflow"; readonly policy: PublicStreamOverflowPolicy; readonly droppedItems: number; readonly droppedBytes: number; readonly replacedItems: number }`
- `PublicStreamOverflowPolicy :: "latest" | "error" | "drop-oldest" | "drop-newest"`
- `PublicStreamPeerSourceLossNotice :: { readonly kind: "source-loss"; readonly scope: "peer"; readonly peerId: string; readonly generation: string; readonly skippedRecords: string | null }`
- `PublicStreamSourceLossNotice :: { readonly kind: "source-loss"; readonly scope: "host-global"; readonly source: "notification-ingress" | "advertisement-ingress"; readonly lostRecords: number }`
- `PublicStreamTerminalNotice :: { readonly kind: "terminal"; readonly reason: PublicStreamTerminalReason; readonly droppedItems: number; readonly droppedBytes: number; readonly replacedItems: number; readonly error?: NormalizedBleError | null | undefined }`
- `PublicStreamTerminalReason :: "service-changed" | "overflow" | "closed" | "source-failed" | "owner-released" | "connection-lost" | "operation-aborted" | "operation-timed-out"`
- `PublicStreamValue :: { readonly kind: "value"; readonly value: Value }`
- `RediscoverGattOptions :: { readonly reason: "service-changed" | "manual"; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `RequiredSecurityOptions :: { readonly state?: OperationOptions | undefined; readonly pair?: PairOptions | undefined }`
- `RetryPolicy :: { readonly initialDelayMs: number; readonly maximumDelayMs: number; readonly multiplier: number; readonly jitter: number; readonly maximumAttempts?: number | undefined; readonly maximumElapsedMs?: number | undefined }`
- `RssiObservation :: { readonly state: BleControlObservationState; readonly rssi: number | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `ScanClause :: { readonly peers?: readonly PeerReference[] | undefined; readonly addresses?: readonly string[] | undefined; readonly services?: { readonly any?: readonly (string | number)[] | undefined; readonly all?: readonly (string | number)[] | undefined; } | undefined; readonly names?: { readonly exact?: readonly string[] | undefined; readonly prefixes?: readonly string[] | undefined; } | undefined; readonly manufacturerData?: { readonly any?: readonly ManufacturerDataPattern[] | undefined; readonly all?: readonly ManufacturerDataPattern[] | undefined; } | undefined; readonly serviceData?: { readonly any?: readonly ServiceDataPattern[] | undefined; readonly all?: readonly ServiceDataPattern[] | undefined; } | undefined; readonly rssi?: { readonly minimum?: number | undefined; readonly maximum?: number | undefined; } | undefined; readonly connectable?: boolean | undefined }`
- `ScanOptions :: { readonly query?: ScanQuery | undefined; readonly duplicates?: "coalesced" | "all" | undefined; readonly delivery?: StreamPolicy | undefined; readonly observation?: { readonly reportLostAfterMs?: number | undefined; readonly includeRawAdvertisement?: boolean | undefined; } | undefined; readonly platform?: ScanPlatformOptions | undefined; readonly signal?: AbortSignal | undefined; readonly timeoutMs?: number | undefined }`
- `ScanPlan :: { readonly sourceQuery: NormalizedScanQuery; readonly queryDigest: string; readonly residualQueryDigest: string; readonly nativeGuarantee: "exact" | "safe-superset"; readonly native: ScanPlanProjection; readonly residual: ScanPlanResidualProjection; readonly unavailable: readonly ScanPredicateDescription[]; readonly limitations: readonly ScanPlanLimitation[]; readonly estimatedCost: "native-only" | "low" | "moderate" | "high" }`
- `ScanPlatformOptions :: AndroidScanPlatformOptions | WinRtScanPlatformOptions | { readonly kind: "corebluetooth"; } | { readonly kind: "web"; } | { readonly kind: "electron"; } | { readonly kind: "tauri"; }`
- `ScanQuery :: { readonly anyOf?: readonly ScanClause[] | undefined; readonly exclude?: readonly ScanClause[] | undefined }`
- `ScanSession :: { readonly plan: ScanPlan | null; readonly stop: () => Promise<CleanupRecord>; readonly observations: PublicBoundedAsyncStream<PublicScanObservation>; readonly events?: AsyncIterable<DiscoveryEvent> | undefined; readonly lossAwareEventsV1?: AsyncIterable<LossAwareDiscoveryEventV1> | undefined; readonly state: AsyncIterable<ScanStateEvent> }`
- `ScanStateEvent :: { readonly state: "active" | "failed" | "starting" | "stopping" | "stopped"; readonly reason?: string | undefined }`
- `SecureConnectionsState :: "unknown" | "unsupported" | "yes" | "no"`
- `SecurityAuthenticationState :: "unknown" | "unsupported" | "authenticated" | "unauthenticated"`
- `SecurityBondState :: "unknown" | "unsupported" | "bonded" | "not-bonded" | "bonding"`
- `SecurityEncryptionState :: "unknown" | "unsupported" | "encrypted" | "not-encrypted"`
- `SecurityPeer :: BlePeer | PeerReference`
- `SecurityRequirement :: "encrypted" | "authenticated"`
- `ServiceDataPattern :: { readonly service: string | number; readonly dataPrefix?: Readonly<Uint8Array<ArrayBufferLike>> | undefined; readonly mask?: Readonly<Uint8Array<ArrayBufferLike>> | undefined }`
- `StreamPolicy :: "balanced" | "latest" | "lossless-bounded" | { readonly preset: "custom"; readonly budget: CustomStreamBudget; }`
- `StreamPreset :: "balanced" | "latest" | "lossless-bounded" | "custom"`
- `SubrateMode :: "low-power" | "high-throughput" | "default" | "low-latency"`
- `SubrateResult :: { readonly state: "unavailable" | "unsupported" | "accepted" | "rejected"; readonly requested: ConnectionSubrateMode; readonly observation: ConnectionParametersObservation | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `UnpairResult :: { readonly outcome: "unsupported" | "unpaired" | "already-unpaired" }`
- `UuidInput :: string | number`
- `WinRtScanPlatformOptions :: { readonly kind: "winrt"; readonly mode?: "active" | "passive" | "none" | undefined; readonly allowExtendedAdvertisements?: boolean | undefined }`
- `WriteMode :: "with-response" | "without-response"`
- `WriteReadinessEvent :: { readonly state: BleControlObservationState; readonly mode: "without-response"; readonly ready: boolean | null; readonly connectionGeneration: string; readonly observedAtMonotonicMs: number; readonly source: BleObservationSource; readonly authority: string; readonly limitations: readonly Limitation[] }`
- `createConnectionSupervisor :: <Session = undefined>(manager: BleManager, peer: string | BlePeer | PeerReference, options: ConnectionSupervisorOptions<Session>) => ConnectionSupervisor<Session>`
- `decodePeerReference :: (value: string) => PeerReference`
- `deserializeContinuationRecordingRecords :: (serialized: string, limits: ContinuationRecordingPrepareOptions) => Pick<ContinuationRecordingBatch, "records" | "bytes">`
- `encodePeerReference :: (reference: PeerReference) => string`
- `mergePeerDirectoryRecords :: (records: readonly PeerDirectoryRecord[]) => readonly BlePeer[]`
- `serializeContinuationRecordingRecords :: (records: readonly { readonly ordinal: number; readonly metadata: ContinuationRecordingMetadata; readonly record: WireDrainRecord | { readonly t: "consumer-registration"; readonly consumer: string; readonly ordinal: number; }; }[]) => string`
- `withRequiredSecurity :: <Value>(security: BleSecurity, peer: SecurityPeer, requirement: SecurityRequirement, action: () => Promise<Value>, options?: RequiredSecurityOptions) => Promise<Value>`
