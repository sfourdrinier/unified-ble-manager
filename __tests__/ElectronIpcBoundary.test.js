// __tests__/ElectronIpcBoundary.test.js

const { ElectronMainBleBinding, ElectronMainBleRouter } = require('../src/electron-main')
const { ElectronRendererBleClient } = require('../src/electron-renderer')
const { createElectronRendererBleManager } = require('../src/electron-renderer')
const { BackendContractError, contractError } = require('../src/backend-contract/errors')
const { IPC_CLIENT_COMPATIBILITY_OFFER } = require('../src/ipc/protocol')
const { monotonicTimestamp, opaqueId, version, versionRange } = require('../src/backend-contract/primitives')
const { BUILT_IN_FEATURE_CATALOG } = require('../src/backend-contract/capabilities')
const { normalizeScanQuery } = require('../src/public/scan-query')
const { snapshotScanPlan } = require('../src/backend-contract/scan-planning')
const { markTerminalEvidenceStageFailure } = require('../src/core/terminal-evidence-stage-failure')

function negotiated(axis) {
  const selected = version(axis, axis === 'ipc-protocol' ? 10 : 1)
  const range = versionRange(selected, selected)
  return { axis, selected, localRange: range, remoteRange: range }
}

function attachment() {
  const backendGeneration = opaqueId('electron-generation', 'backend-generation', 'electron')
  return {
    attachmentId: opaqueId('electron-attachment', 'attachment', 'electron'),
    backendInstanceId: opaqueId('electron-backend', 'backend-instance', 'electron'),
    backendGeneration,
    adapter: {
      adapterId: opaqueId('electron-adapter', 'adapter', 'electron'),
      displayName: null,
      state: {
        availability: 'available',
        authorization: 'granted',
        power: 'on',
        heard: null,
        backendGeneration,
        updatedAt: monotonicTimestamp(1),
        safeReason: null
      },
      adapterGeneration: opaqueId('electron-adapter-generation', 'adapter-generation', 'electron'),
      limitations: []
    }
  }
}

function versions() {
  return {
    backendContract: negotiated('backend-contract'),
    capabilitySchema: negotiated('capability-schema'),
    eventSchema: negotiated('event-schema'),
    traceFormat: negotiated('trace-format')
  }
}

function rendererLease(value) {
  return {
    leaseId: opaqueId(`renderer-lease-${value}`, 'renderer-lease', `electron:${value}`),
    generation: opaqueId(`renderer-lease-generation-${value}`, 'renderer-lease-generation', `electron:${value}`)
  }
}

function rendererBootstrap(value) {
  const currentAttachment = attachment()
  return {
    attachment: currentAttachment,
    attachmentId: currentAttachment.attachmentId,
    versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
    capabilities: emptyCapabilitySnapshot(currentAttachment),
    renderer: {
      clientId: opaqueId(`renderer-client-${value}`, 'client', `electron:${value}`),
      windowScope: `renderer-window-${value}`,
      sessionScope: `renderer-session-${value}`
    },
    rendererLease: rendererLease(value)
  }
}

function emptyCapabilitySnapshot(currentAttachment) {
  return { schemaVersion: 2, backendGeneration: currentAttachment.backendGeneration, descriptors: [] }
}

function completeCapabilityDescriptors() {
  const schema = versionRange(version('capability-schema', 1), version('capability-schema', 1))
  const limitation = {
    code: 'not-implemented',
    explanation: 'boundary fixture capability is not implemented',
    affectedGuarantee: 'support'
  }
  return BUILT_IN_FEATURE_CATALOG.map(entry => ({
    id: entry.id,
    state: entry.id === 'connection:direct' || entry.id === 'connection:rssi' ? 'limited' : 'unsupported',
    selectedSchemaRange: schema,
    implementationOrigin: 'backend-native',
    tck: {
      suiteId: entry.requiredTckSuiteId,
      requiredScenarioIds: ['capability.truth-limits-evidence-and-binding'],
      contractRange: schema
    },
    evidence: {
      receiptId: `electron-test-${entry.id}`,
      evidenceLevel: entry.id === 'connection:direct' || entry.id === 'connection:rssi' ? 'deterministic' : 'blocked',
      implementationVersion: 'test',
      sourceDigest: `electron-test-${entry.id}`,
      scenarioIds: ['capability.truth-limits-evidence-and-binding'],
      limitations: [limitation]
    },
    limitations: [limitation],
    limits: { availability: { maximum: 1, minimum: null, unit: 'boolean' } }
  }))
}

function createSender(client, windowScope, sessionScope) {
  const destroyedListeners = []
  const navigationStartListeners = []
  const navigationRedirectListeners = []
  const navigationListeners = []
  const navigationFailureListeners = []
  const provisionalNavigationFailureListeners = []
  const renderProcessGoneListeners = []
  const mainFrame = Object.freeze({ processId: 10, routingId: 20 })
  let destroyed = false
  return {
    mainFrame,
    sent: [],
    trusted: {
      authenticatedClientId: opaqueId(client, 'client', `electron:${client}`),
      authenticatedWindowScope: windowScope,
      authenticatedSessionScope: sessionScope
    },
    isDestroyed: () => destroyed,
    once: (event, listener) => {
      if (event === 'destroyed') {
        destroyedListeners.push(listener)
      }
    },
    on(event, listener) {
      if (event === 'did-start-navigation') {
        navigationStartListeners.push(listener)
      } else if (event === 'did-redirect-navigation') {
        navigationRedirectListeners.push(listener)
      } else if (event === 'did-navigate') {
        navigationListeners.push(listener)
      } else if (event === 'did-fail-load') {
        navigationFailureListeners.push(listener)
      } else if (event === 'did-fail-provisional-load') {
        provisionalNavigationFailureListeners.push(listener)
      } else if (event === 'render-process-gone') {
        renderProcessGoneListeners.push(listener)
      }
    },
    removeListener(event, listener) {
      const listeners =
        event === 'destroyed'
          ? destroyedListeners
          : event === 'did-start-navigation'
            ? navigationStartListeners
            : event === 'did-redirect-navigation'
              ? navigationRedirectListeners
              : event === 'did-navigate'
                ? navigationListeners
                : event === 'did-fail-load'
                  ? navigationFailureListeners
                  : event === 'did-fail-provisional-load'
                    ? provisionalNavigationFailureListeners
                    : event === 'render-process-gone'
                      ? renderProcessGoneListeners
                      : null
      if (listeners === null) return
      const index = listeners.indexOf(listener)
      if (index >= 0) {
        listeners.splice(index, 1)
      }
    },
    send(channel, event) {
      this.sent.push({ channel, event })
    },
    destroyedListenerCount() {
      return destroyedListeners.length
    },
    navigationListenerCount() {
      return (
        navigationStartListeners.length +
        navigationRedirectListeners.length +
        navigationListeners.length +
        navigationFailureListeners.length +
        provisionalNavigationFailureListeners.length
      )
    },
    renderProcessGoneListenerCount() {
      return renderProcessGoneListeners.length
    },
    startNavigation({ url = 'app://bundle/replacement', isSameDocument = false, isMainFrame = true } = {}) {
      const details = { url, isSameDocument, isMainFrame }
      for (const listener of [...navigationStartListeners]) {
        listener(details)
      }
    },
    redirectNavigation(url) {
      const details = { url, isSameDocument: false, isMainFrame: true }
      for (const listener of [...navigationRedirectListeners]) listener(details)
    },
    finishInitialNavigation() {
      for (const listener of [...navigationListeners]) listener()
    },
    failNavigation(event, url = 'app://bundle/replacement') {
      const args = [{}, -3, 'ERR_ABORTED', url, true, 10, 20]
      const listeners =
        event === 'did-fail-provisional-load' ? provisionalNavigationFailureListeners : navigationFailureListeners
      for (const listener of [...listeners]) listener(...args)
    },
    commitNavigation(mainFrame) {
      this.mainFrame = Object.freeze(mainFrame)
      for (const listener of [...navigationListeners]) listener()
    },
    renderProcessGone() {
      for (const listener of [...renderProcessGoneListeners]) {
        listener()
      }
    },
    destroy() {
      destroyed = true
      const listeners = destroyedListeners.splice(0, destroyedListeners.length)
      for (const listener of listeners) {
        listener()
      }
    }
  }
}

function deferred() {
  let resolve
  let reject
  const promise = new Promise((settle, fail) => {
    resolve = settle
    reject = fail
  })
  return { promise, reject, resolve }
}

function createControlledStream() {
  const queued = []
  const waiters = []
  let closed = false
  let failure = null

  function settleWaiters() {
    while (waiters.length > 0 && (queued.length > 0 || closed || failure !== null)) {
      const waiter = waiters.shift()
      if (failure !== null) {
        waiter.reject(failure)
      } else if (queued.length > 0) {
        waiter.resolve({ done: false, value: queued.shift() })
      } else {
        waiter.resolve({ done: true, value: undefined })
      }
    }
  }

  return {
    close() {
      closed = true
      settleWaiters()
    },
    fail(error) {
      failure = error
      settleWaiters()
    },
    push(value) {
      queued.push(value)
      settleWaiters()
    },
    [Symbol.asyncIterator]() {
      return {
        next() {
          if (failure !== null) {
            return Promise.reject(failure)
          }
          if (queued.length > 0) {
            return Promise.resolve({ done: false, value: queued.shift() })
          }
          if (closed) {
            return Promise.resolve({ done: true, value: undefined })
          }
          const next = deferred()
          waiters.push(next)
          return next.promise
        }
      }
    }
  }
}

function createConnectionLifecycleStream() {
  const queued = []
  const waiters = []
  let closed = false
  let returnCount = 0

  function settleWaiters() {
    while (waiters.length > 0 && (queued.length > 0 || closed)) {
      const waiter = waiters.shift()
      if (queued.length > 0) {
        waiter.resolve({ done: false, value: queued.shift() })
      } else {
        waiter.resolve({ done: true, value: undefined })
      }
    }
  }

  return {
    close() {
      closed = true
      settleWaiters()
    },
    push(value) {
      queued.push(value)
      settleWaiters()
    },
    returnCount() {
      return returnCount
    },
    [Symbol.asyncIterator]() {
      return {
        next() {
          if (queued.length > 0) {
            return Promise.resolve({ done: false, value: queued.shift() })
          }
          if (closed) {
            return Promise.resolve({ done: true, value: undefined })
          }
          const next = deferred()
          waiters.push(next)
          return next.promise
        },
        return() {
          returnCount += 1
          closed = true
          settleWaiters()
          return Promise.resolve({ done: true, value: undefined })
        }
      }
    }
  }
}

function released() {
  return { state: 'released', failures: [] }
}

function diagnosticPlan(query) {
  return snapshotScanPlan({
    sourceQuery: query,
    queryDigest: query.digest,
    residualQueryDigest: query.digest,
    nativeGuarantee: 'safe-superset',
    native: { predicates: [], complete: false },
    residual: { query, predicates: [], complete: true },
    unavailable: [],
    limitations: [],
    estimatedCost: 'high'
  })
}

function failed(resourceKind) {
  return {
    state: 'release-failed',
    failures: [
      {
        resourceKind,
        error: {
          code: 'platform.failure',
          domain: 'cleanup',
          operation: `test.${resourceKind}`,
          platform: null,
          retryability: 'never'
        }
      }
    ]
  }
}

function characteristicPath() {
  return {
    serviceUuid: '0000180d-0000-1000-8000-00805f9b34fb',
    serviceOccurrence: 0,
    characteristicUuid: '00002a37-0000-1000-8000-00805f9b34fb',
    characteristicOccurrence: 0
  }
}

function createDatabase(subscription) {
  return {
    async snapshot() {
      return { characteristics: [{ path: characteristicPath() }] }
    },
    async subscribe() {
      return subscription
    }
  }
}

function createConnection(
  peerId,
  database,
  disconnect = jest.fn(async () => released()),
  events = createConnectionLifecycleStream(),
  rediscoveredDatabase = database
) {
  return {
    peerId,
    connectionId: `connection-${peerId}`,
    connectionGeneration: `connection-generation-${peerId}`,
    discover: jest.fn(async () => database),
    rediscoverGatt: jest.fn(async () => rediscoveredDatabase),
    disconnect,
    events
  }
}

function connectionLifecycleEvent(fixture, connection, cause, previous = 'connected') {
  return {
    kind: 'connection-lifecycle',
    attachment: fixture.currentAttachment,
    attachmentId: fixture.currentAttachment.attachmentId,
    peerId: connection.peerId,
    connectionId: connection.connectionId,
    connectionGeneration: connection.connectionGeneration,
    ownerLeaseId: `owner-lease-${connection.peerId}`,
    sequence: 1,
    backendIngressOrdinal: cause === 'adapter-loss' || cause === 'backend-restart' ? 8 : null,
    previous,
    current:
      cause === 'peer-link-loss' || cause === 'adapter-loss' || cause === 'backend-restart' ? 'lost' : 'connected',
    cause
  }
}

function createMainFixture(
  managerOverrides = {},
  backendOverride = undefined,
  realManager = undefined,
  routerOverrides = {}
) {
  const currentAttachment = attachment()
  const manager = realManager ?? {
    attachedBackend: {
      attachment: { attachment: currentAttachment },
      ...(backendOverride === undefined ? {} : { backend: backendOverride })
    },
    identity: { versions: versions() },
    capabilities: () => [],
    planScan: jest.fn(query => diagnosticPlan(query)),
    onAttachmentAdvanced: () => () => undefined,
    destroy: jest.fn(async () => ({ state: 'released', failures: [] })),
    ...managerOverrides
  }
  const router = new ElectronMainBleRouter({
    manager,
    maximumMessageBytes: 4096,
    maximumOutstandingOperations: 2,
    maximumRetainedBytes: 8192,
    publish: async () => 'terminalized',
    ...routerOverrides
  })
  const port = {
    handler: null,
    rawHandler: null,
    handle(channel, handler) {
      expect(channel).toBe('unified-ble-manager:v2')
      this.rawHandler = handler
      this.handler = (event, request) =>
        handler(
          {
            ...event,
            frameId: event.frameId ?? event.sender.mainFrame.routingId,
            processId: event.processId ?? event.sender.mainFrame.processId
          },
          request
        )
    },
    removeHandler: jest.fn()
  }
  const authenticate = jest.fn(event => event.sender.trusted)
  const binding = new ElectronMainBleBinding({
    router,
    port,
    authenticate
  })
  binding.install()
  return {
    authenticate,
    binding,
    currentAttachment: realManager?.attachedBackend.attachment.attachment ?? currentAttachment,
    manager,
    port,
    router,
    versions: manager.identity.versions
  }
}

function routeRequest(current, bootstrapValue, ordinal) {
  return {
    kind: 'route',
    envelope: {
      // An envelope must repeat the complete negotiated axes returned by this
      // bootstrap.  The current client offer is a range (v6..v10), whereas a
      // renderer lease records that range as well as the selected v10; an
      // independently reconstructed singleton v10 axes is not the same lease
      // contract.
      versions: bootstrapValue.versions,
      attachment: current.currentAttachment,
      attachmentId: current.currentAttachment.attachmentId,
      renderer: bootstrapValue.renderer,
      rendererLease: bootstrapValue.rendererLease,
      correlation: opaqueId(`operation-${ordinal}`, 'ipc-operation', `electron:operation-${ordinal}`),
      dispatchEpoch: opaqueId(`dispatch-${ordinal}`, 'ipc-dispatch-epoch', `electron:operation-${ordinal}`),
      command: 'scan.stop',
      payload: { scanHandle: 'not-owned' },
      binaryPayload: null
    }
  }
}

function commandRequest(current, renderer, ordinal, command, payload, binaryPayload = null) {
  const routedPayload =
    command === 'scan.start' && payload.query === undefined ? { ...payload, query: normalizeScanQuery() } : payload
  return {
    kind: 'route',
    envelope: {
      ...routeRequest(current, renderer, ordinal).envelope,
      command,
      payload: routedPayload,
      binaryPayload
    }
  }
}

async function bootstrap(current, sender, offer = IPC_CLIENT_COMPATIBILITY_OFFER) {
  const response = await current.port.handler({ sender }, { kind: 'bootstrap', offer })
  if (response.kind === 'failure') {
    throw new BackendContractError(response.error)
  }
  expect(response.kind).toBe('bootstrap')
  return response.bootstrap
}

async function readyConnectionEvents(current, sender, renderer, ordinal, connectionEventsHandle) {
  await expect(
    current.port.handler(
      { sender },
      commandRequest(current, renderer, ordinal, 'connection.events.ready', {
        connectionEventsHandle,
        deadline: null
      })
    )
  ).resolves.toMatchObject({ kind: 'route', payload: { state: 'ready' } })
}

function expectIpcFailure(response, error) {
  return expect(response).resolves.toMatchObject({ kind: 'failure', error })
}

async function flushAsyncWork() {
  for (let index = 0; index < 6; index += 1) {
    await Promise.resolve()
  }
}

async function awaitRendererRetirement(binding) {
  const releases = [...binding.renderers.values()]
    .map(renderer => renderer.releaseResult)
    .filter(result => result !== null)
  await Promise.all(releases)
}

describe('Electron v4 IPC boundary', () => {
  test('delivers recovery availability only after binding registration, re-announces on rebind, and keeps it server-side v10-only', async () => {
    const { DesktopRustCoreBackend } = require('../src/backends/desktop/desktop-rust-core-provider')
    const backend = Object.create(DesktopRustCoreBackend.prototype)
    backend.orderedFinishedObservers = new Set()
    backend.orderedRecorderSessions = new Map()
    backend.assertAlive = () => undefined
    backend.recoverTerminalEvidenceForRecipientWithStatus = jest.fn(async () => ({ records: [], busyProducers: [] }))
    const recovery = {
      provenance: {
        peerId: 'private-peer',
        selector: {
          serviceUuid: '180d',
          serviceOccurrence: 0,
          characteristicUuid: '2a37',
          characteristicOccurrence: 0
        },
        contiguousRead: '0',
        acknowledged: false,
        producerAck: 'not-started'
      },
      read: jest.fn(async () => ({ offset: '0', nextOffset: '0', bytes: new Uint8Array(), done: true })),
      acknowledge: jest.fn(async () => undefined)
    }
    backend.durablePeerNotificationFailureRecoveries = () => [recovery]
    const current = createMainFixture({}, backend, undefined, { grantPeerFailureRecovery: () => true })
    const sender = createSender('recovery-client', 'recovery-window', 'recovery-session')
    const renderer = await bootstrap(current, sender)
    expect(sender.sent).toHaveLength(1)
    expect(sender.sent[0].event.item).toMatchObject({
      kind: 'value',
      value: { code: 'gatt.peer-failure-recovery-available' }
    })
    const listRequest = commandRequest(current, renderer, 1, 'peerFailureRecovery.list', {})
    listRequest.envelope.versions = renderer.versions
    const listed = await current.port.handler({ sender }, listRequest)
    expect(listed).toMatchObject({ kind: 'route', payload: { recoveries: [{ peerId: 'private-peer' }] } })

    sender.startNavigation()
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await awaitRendererRetirement(current.binding)
    const rebound = createSender('recovery-client', 'recovery-window', 'recovery-session')
    const reboundRenderer = await bootstrap(current, rebound)
    expect(reboundRenderer.rendererLease).not.toEqual(renderer.rendererLease)
    expect(rebound.sent).toHaveLength(1)
    expect(rebound.sent[0].event.item).toMatchObject({
      kind: 'value',
      value: { code: 'gatt.peer-failure-recovery-available' }
    })

    const v6Offer = {
      ...IPC_CLIENT_COMPATIBILITY_OFFER,
      ipcProtocol: versionRange(version('ipc-protocol', 6), version('ipc-protocol', 6))
    }
    const v6Sender = createSender('recovery-v6-client', 'recovery-v6-window', 'recovery-v6-session')
    const v6Renderer = await bootstrap(current, v6Sender, v6Offer)
    expect(v6Sender.sent).toHaveLength(0)
    for (const command of ['peerFailureRecovery.list', 'peerFailureRecovery.read', 'peerFailureRecovery.ack']) {
      const request = commandRequest(
        current,
        v6Renderer,
        command === 'peerFailureRecovery.list' ? 1 : command === 'peerFailureRecovery.read' ? 2 : 3,
        command,
        command === 'peerFailureRecovery.read'
          ? { handleId: 'unknown', offset: '0' }
          : command === 'peerFailureRecovery.ack'
            ? { handleId: 'unknown' }
            : {}
      )
      request.envelope.versions = v6Renderer.versions
      await expectIpcFailure(current.port.handler({ sender: v6Sender }, request), { code: 'capability.unsupported' })
    }
    expect(recovery.read).not.toHaveBeenCalled()
    expect(recovery.acknowledge).not.toHaveBeenCalled()
    await current.binding.destroy()
  })

  test('does not conceal configured terminal-evidence recovery unavailability at bootstrap', async () => {
    const { DesktopRustCoreBackend } = require('../src/backends/desktop/desktop-rust-core-provider')
    const backend = Object.create(DesktopRustCoreBackend.prototype)
    backend.orderedFinishedObservers = new Set()
    backend.orderedRecorderSessions = new Map()
    backend.assertAlive = () => undefined
    backend.hasTerminalEvidenceRecovery = () => true
    backend.recoverTerminalEvidenceForRecipientWithStatus = jest.fn(async () => {
      throw contractError('capability.unsupported', 'restoration', 'test.terminal-evidence.recover')
    })
    const current = createMainFixture({}, backend)
    const sender = createSender('terminal-evidence-client', 'terminal-evidence-window', 'terminal-evidence-session')
    await expect(bootstrap(current, sender)).rejects.toMatchObject({ normalized: { code: 'capability.unsupported' } })
    expect(backend.recoverTerminalEvidenceForRecipientWithStatus).toHaveBeenCalledTimes(1)
    await current.binding.destroy()
  })

  test('preserves configured terminal-evidence recovery malformed failures at bootstrap', async () => {
    const { DesktopRustCoreBackend } = require('../src/backends/desktop/desktop-rust-core-provider')
    const backend = Object.create(DesktopRustCoreBackend.prototype)
    backend.orderedFinishedObservers = new Set()
    backend.orderedRecorderSessions = new Map()
    backend.assertAlive = () => undefined
    backend.hasTerminalEvidenceRecovery = () => true
    backend.recoverTerminalEvidenceForRecipientWithStatus = jest.fn(async () => {
      throw contractError('protocol.malformed', 'restoration', 'test.terminal-evidence.recover')
    })
    const current = createMainFixture({}, backend)
    const sender = createSender(
      'malformed-terminal-evidence-client',
      'malformed-terminal-evidence-window',
      'malformed-terminal-evidence-session'
    )
    await expect(bootstrap(current, sender)).rejects.toMatchObject({ normalized: { code: 'protocol.malformed' } })
    expect(backend.recoverTerminalEvidenceForRecipientWithStatus).toHaveBeenCalledTimes(1)
    await current.binding.destroy()
  })

  test('does not query an explicitly unavailable legacy terminal-evidence recovery surface', async () => {
    const { DesktopRustCoreBackend } = require('../src/backends/desktop/desktop-rust-core-provider')
    const backend = Object.create(DesktopRustCoreBackend.prototype)
    backend.orderedFinishedObservers = new Set()
    backend.orderedRecorderSessions = new Map()
    backend.assertAlive = () => undefined
    backend.hasTerminalEvidenceRecovery = () => false
    backend.recoverTerminalEvidenceForRecipientWithStatus = jest.fn(async () => {
      throw new Error('legacy recovery must not be called')
    })
    const current = createMainFixture({}, backend)
    const sender = createSender(
      'legacy-terminal-evidence-client',
      'legacy-terminal-evidence-window',
      'legacy-terminal-evidence-session'
    )
    await expect(bootstrap(current, sender)).resolves.toMatchObject({ rendererLease: expect.any(Object) })
    expect(backend.recoverTerminalEvidenceForRecipientWithStatus).not.toHaveBeenCalled()
    await current.binding.destroy()
  })

  test('projects trusted scan recovery through generation-bound aliases and rejects forged, legacy, and stale routes', async () => {
    const recovery = {
      owners: jest.fn(async () => [
        {
          handleId: 'native-owner',
          prepared: true,
          producerFinished: true,
          rawRetired: false,
          rawReleased: false,
          memberCount: 1,
          released: false
        }
      ]),
      member: jest.fn(async () => ({ recipient: 'recipient', delivery: 'delivery' })),
      head: jest.fn(async () => ({ handleId: 'native-head', contiguousRead: '0', acknowledged: false })),
      read: jest.fn(async () => ({ offset: '0', nextOffset: '3', bytes: new Uint8Array([1, 2, 3]), done: true })),
      acknowledge: jest.fn(async () => undefined),
      retire: jest.fn(async () => undefined),
      release: jest.fn(async () => undefined),
      finalizeRelease: jest.fn(async () => 'native-cleanup'),
      pendingCleanupReceipts: jest.fn(async () => ['native-cleanup']),
      retireCleanup: jest.fn(async () => undefined),
      rawInfo: jest.fn(async () => ({ memberCount: 1, tokenCount: 1 })),
      rawMember: jest.fn(async () => ({ recipient: 'recipient', delivery: 'delivery' })),
      rawToken: jest.fn(async () => ({ kind: 'bytes', total: 3, bytes: [1, 2, 3] })),
      rawRetire: jest.fn(async () => undefined),
      rawRelease: jest.fn(async () => undefined),
      rawFinalize: jest.fn(async () => 'native-raw-cleanup')
    }
    const current = createMainFixture({}, undefined, undefined, { grantScanFailureRecovery: () => [recovery] })
    const sender = createSender('scan-recovery-client', 'scan-recovery-window', 'scan-recovery-session')
    const renderer = await bootstrap(current, sender)
    const route = async (correlationId, command, payload) => {
      const request = commandRequest(current, renderer, correlationId, command, payload)
      request.envelope.versions = renderer.versions
      return current.port.handler({ sender }, request)
    }
    const listed = await route(1, 'scanFailureRecovery.list', {})
    const recoveryId = listed.payload.recoveries[0].handleId
    expect(recoveryId).not.toBe('native-owner')
    const owners = await route(2, 'scanFailureRecovery.owners', { recoveryId })
    const ownerId = owners.payload.owners[0].handleId
    expect(ownerId).not.toBe('native-owner')
    const head = await route(3, 'scanFailureRecovery.head', { recoveryId, handleId: ownerId, index: 0 })
    const headId = head.payload.head.handleId
    const page = await route(4, 'scanFailureRecovery.read', { recoveryId, handleId: headId, offset: '0' })
    expect(page.payload.bytes).toEqual(new Uint8Array([1, 2, 3]))
    const refreshedOwners = await route(5, 'scanFailureRecovery.owners', { recoveryId })
    expect(refreshedOwners.payload.owners[0].handleId).toBe(ownerId)
    await expect(
      route(6, 'scanFailureRecovery.read', { recoveryId, handleId: headId, offset: '0' })
    ).resolves.toMatchObject({
      kind: 'route'
    })
    await route(7, 'scanFailureRecovery.raw.token', { recoveryId, handleId: ownerId, index: 0, offset: 0, maxBytes: 3 })
    expect(recovery.rawToken).toHaveBeenCalledWith('native-owner', 0, 0, 3)
    const cleanup = await route(8, 'scanFailureRecovery.cleanup.list', { recoveryId })
    expect(cleanup.payload.cleanupReceiptIds).toHaveLength(1)
    expect(cleanup.payload.cleanupReceiptIds[0]).not.toBe('native-cleanup')
    await expectIpcFailure(
      route(9, 'scanFailureRecovery.read', { recoveryId: 'forged', handleId: headId, offset: '0' }),
      { code: 'ownership.denied' }
    )
    sender.startNavigation()
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await awaitRendererRetirement(current.binding)
    await expectIpcFailure(route(10, 'scanFailureRecovery.read', { recoveryId, handleId: headId, offset: '0' }), {
      code: 'ownership.denied'
    })
    const v6Offer = {
      ...IPC_CLIENT_COMPATIBILITY_OFFER,
      ipcProtocol: versionRange(version('ipc-protocol', 6), version('ipc-protocol', 6))
    }
    const legacySender = createSender('scan-recovery-v6-client', 'scan-recovery-v6-window', 'scan-recovery-v6-session')
    const legacyRenderer = await bootstrap(current, legacySender, v6Offer)
    const legacyRequest = commandRequest(current, legacyRenderer, 11, 'scanFailureRecovery.list', {})
    legacyRequest.envelope.versions = legacyRenderer.versions
    await expectIpcFailure(current.port.handler({ sender: legacySender }, legacyRequest), {
      code: 'capability.unsupported'
    })
    await current.binding.destroy()

    const denied = createMainFixture()
    const deniedSender = createSender(
      'scan-recovery-denied-client',
      'scan-recovery-denied-window',
      'scan-recovery-denied-session'
    )
    const deniedRenderer = await bootstrap(denied, deniedSender)
    const deniedRequest = commandRequest(denied, deniedRenderer, 12, 'scanFailureRecovery.list', {})
    deniedRequest.envelope.versions = deniedRenderer.versions
    await expectIpcFailure(denied.port.handler({ sender: deniedSender }, deniedRequest), { code: 'ownership.denied' })
    await denied.binding.destroy()
  })

  test('does not retire a lease when the initial document commits after renderer bootstrap', async () => {
    const current = createMainFixture()
    const sender = createSender('client-initial-navigation', 'window-initial-navigation', 'session-initial-navigation')
    const renderer = await bootstrap(current, sender)

    sender.finishInitialNavigation()
    await flushAsyncWork()

    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, renderer, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    expect(current.router.resources.has(String(renderer.rendererLease.leaseId))).toBe(true)
    await current.binding.destroy()
  })

  test('does not arm lease retirement for same-document or child-frame navigation starts', async () => {
    const current = createMainFixture()
    const sender = createSender('client-non-replacing-navigation', 'window-non-replacing', 'session-non-replacing')
    const renderer = await bootstrap(current, sender)

    sender.startNavigation({ isSameDocument: true })
    sender.finishInitialNavigation()
    sender.startNavigation({ isMainFrame: false })
    sender.finishInitialNavigation()
    await flushAsyncWork()

    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, renderer, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    expect(current.router.resources.has(String(renderer.rendererLease.leaseId))).toBe(true)
    await current.binding.destroy()
  })

  test('rejects malformed host frame identity before authentication, validation, or routing', async () => {
    const current = createMainFixture()
    const sender = createSender('client-malformed-frame', 'window-malformed-frame', 'session-malformed-frame')
    const validateRequest = jest.spyOn(current.router, 'validateRequest')
    const dispatch = jest.spyOn(current.router, 'dispatch')

    await expectIpcFailure(
      current.port.rawHandler({ sender }, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }),
      {
        code: 'protocol.malformed',
        operation: 'electron-main-binding.frame-identity'
      }
    )

    expect(current.authenticate).not.toHaveBeenCalled()
    expect(validateRequest).not.toHaveBeenCalled()
    expect(dispatch).not.toHaveBeenCalled()
    expect(current.router.resources).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('rejects a null host main-frame identity as a malformed request', async () => {
    const current = createMainFixture()
    const sender = createSender('client-null-frame', 'window-null-frame', 'session-null-frame')
    sender.mainFrame = null
    const validateRequest = jest.spyOn(current.router, 'validateRequest')
    const dispatch = jest.spyOn(current.router, 'dispatch')

    await expectIpcFailure(
      current.port.rawHandler(
        { sender, frameId: 20, processId: 10 },
        { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
      ),
      {
        code: 'protocol.malformed',
        operation: 'electron-main-binding.frame-identity'
      }
    )

    expect(current.authenticate).not.toHaveBeenCalled()
    expect(validateRequest).not.toHaveBeenCalled()
    expect(dispatch).not.toHaveBeenCalled()
    expect(current.router.resources).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test.each([
    ['a null IPC request', null],
    ['a malformed route request', { kind: 'route', envelope: null }]
  ])('returns a safe protocol failure for %s', async (_description, request) => {
    const current = createMainFixture()
    const sender = createSender('client-malformed-request', 'window-malformed-request', 'session-malformed-request')
    const validateRequest = jest.spyOn(current.router, 'validateRequest')

    await expectIpcFailure(current.port.rawHandler({ sender, frameId: 20, processId: 10 }, request), {
      code: 'protocol.malformed',
      domain: 'ipc',
      operation: 'electron-main-binding.request',
      platform: null,
      retryability: 'never'
    })

    expect(validateRequest).not.toHaveBeenCalled()
    await current.binding.destroy()
  })

  test('rejects every request kind from a child frame before allocating or routing ownership', async () => {
    const current = createMainFixture()
    const sender = createSender('client-child-frame', 'window-child-frame', 'session-child-frame')
    const dispatch = jest.spyOn(current.router, 'dispatch')
    const childEvent = { sender, frameId: sender.mainFrame.routingId + 1, processId: sender.mainFrame.processId }

    await expectIpcFailure(
      current.port.handler(childEvent, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }),
      {
        code: 'ownership.denied',
        operation: 'electron-main-binding.main-frame'
      }
    )
    expect(dispatch).not.toHaveBeenCalled()

    const renderer = await bootstrap(current, sender)
    const requests = [
      routeRequest(current, renderer, 1),
      { kind: 'release', rendererLease: renderer.rendererLease },
      { kind: 'event.ack', rendererLease: renderer.rendererLease, eventId: 'child-frame-event' }
    ]
    for (const request of requests) {
      await expectIpcFailure(current.port.handler(childEvent, request), {
        code: 'ownership.denied',
        operation: 'electron-main-binding.main-frame'
      })
    }
    expect(dispatch).toHaveBeenCalledTimes(1)
    expect(current.router.resources).toHaveProperty('size', 1)
    await current.binding.destroy()
  })

  test('binds two authenticated renderers and rejects a cross-client opaque-handle route', async () => {
    const current = createMainFixture()
    const senderA = createSender('client-a', 'window-a', 'session-a')
    const senderB = createSender('client-b', 'window-b', 'session-b')
    const bootstrapA = await current.port.handler(
      { sender: senderA },
      { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
    )
    const bootstrapB = await current.port.handler(
      { sender: senderB },
      { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
    )

    expect(bootstrapA.kind).toBe('bootstrap')
    expect(bootstrapB.kind).toBe('bootstrap')
    await expectIpcFailure(current.port.handler({ sender: senderB }, routeRequest(current, bootstrapA.bootstrap, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-binding.sender-binding'
    })

    senderA.destroy()
    await Promise.resolve()
    await Promise.resolve()
    await expectIpcFailure(current.port.handler({ sender: senderA }, routeRequest(current, bootstrapA.bootstrap, 2)), {
      code: 'lifecycle.invalid-state'
    })
    await current.binding.destroy()
  })

  test('keeps the successor lease active when StrictMode cleanup releases an overlapping bootstrap', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest.fn(async () => {
      scanStream.close()
      return released()
    })
    const current = createMainFixture({
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-strict-mode', 'window-strict-mode', 'session-strict-mode')
    const firstBootstrap = await bootstrap(current, sender)
    const successorBootstrap = await bootstrap(current, sender)

    expect(successorBootstrap.rendererLease).not.toEqual(firstBootstrap.rendererLease)
    await expect(bootstrap(current, sender)).rejects.toMatchObject({
      normalized: { code: 'stream.quota', operation: 'electron-main-arbiter.renderer-leases' }
    })
    expect(current.router.resources).toHaveProperty('size', 2)
    await expect(
      current.port.handler({ sender }, { kind: 'release', rendererLease: firstBootstrap.rendererLease })
    ).resolves.toEqual({ kind: 'release', cleanup: released() })
    expect(current.router.resources.has(String(firstBootstrap.rendererLease.leaseId))).toBe(false)
    expect(current.router.resources.has(String(successorBootstrap.rendererLease.leaseId))).toBe(true)
    const replacementBootstrap = await bootstrap(current, sender)
    expect(current.router.resources).toHaveProperty('size', 2)

    const scanResponse = await current.port.handler(
      { sender },
      commandRequest(current, successorBootstrap, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )
    expect(scanResponse).toMatchObject({ kind: 'route', payload: { handle: expect.any(String) } })

    await expect(
      current.port.handler({ sender }, { kind: 'release', rendererLease: firstBootstrap.rendererLease })
    ).resolves.toEqual({ kind: 'release', cleanup: released() })
    expect(
      current.router.resources
        .get(String(successorBootstrap.rendererLease.leaseId))
        .scans.has(scanResponse.payload.handle)
    ).toBe(true)
    expect(current.router.resources.has(String(replacementBootstrap.rendererLease.leaseId))).toBe(true)

    sender.destroy()
    await flushAsyncWork()
    await new Promise(resolve => setImmediate(resolve))
    await flushAsyncWork()
    expect(scanStop).toHaveBeenCalledTimes(1)
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('keeps leases through speculative navigation and releases the old frame before replacement bootstrap', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest.fn(async () => {
      scanStream.close()
      return released()
    })
    const current = createMainFixture({
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-reload', 'window-reload', 'session-reload')
    const firstBootstrap = await bootstrap(current, sender)
    await bootstrap(current, sender)
    await current.port.handler(
      { sender },
      commandRequest(current, firstBootstrap, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )

    sender.startNavigation()
    expect(current.router.resources).toHaveProperty('size', 2)
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, firstBootstrap, 2)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })

    sender.mainFrame = Object.freeze({ processId: 11, routingId: 21 })
    const replacementBootstrap = await bootstrap(current, sender)

    expect(scanStop).toHaveBeenCalledTimes(1)
    expect(current.router.resources).toHaveProperty('size', 1)
    expect(current.router.resources.has(String(replacementBootstrap.rendererLease.leaseId))).toBe(true)
    expect(sender.destroyedListenerCount()).toBe(1)
    expect(sender.navigationListenerCount()).toBe(5)
    expect(sender.renderProcessGoneListenerCount()).toBe(1)
    await current.binding.destroy()
  })

  test('retires a lease bootstrapped after replacement navigation already started', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest.fn(async () => {
      scanStream.close()
      return released()
    })
    const current = createMainFixture({
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-navigation-bootstrap-race', 'window-navigation-race', 'session-navigation-race')
    await bootstrap(current, sender)

    sender.startNavigation()
    const admittedDuringNavigation = await bootstrap(current, sender)
    await current.port.handler(
      { sender },
      commandRequest(current, admittedDuringNavigation, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await flushAsyncWork()
    await new Promise(resolve => setImmediate(resolve))
    await flushAsyncWork()

    expect(scanStop).toHaveBeenCalledTimes(1)
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('preserves a replacement-document lease bootstrapped before its navigation commit', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-replacement-document',
      'window-replacement-document',
      'session-replacement-document'
    )
    const outgoing = await bootstrap(current, sender)

    sender.startNavigation()
    const replacementFrame = Object.freeze({ processId: 11, routingId: 21 })
    sender.mainFrame = replacementFrame
    const replacement = await bootstrap(current, sender)
    sender.commitNavigation(replacementFrame)
    await flushAsyncWork()

    expect(current.router.resources.has(String(outgoing.rendererLease.leaseId))).toBe(false)
    expect(current.router.resources.has(String(replacement.rendererLease.leaseId))).toBe(true)
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, replacement, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    await current.binding.destroy()
  })

  test('preserves a replacement-document lease when Electron reuses the outgoing frame identity', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-reused-frame-document',
      'window-reused-frame-document',
      'session-reused-frame-document'
    )
    const outgoing = await bootstrap(current, sender)

    sender.startNavigation({ url: 'app://bundle/replacement' })
    const replacementResponse = await current.port.handler(
      { sender, senderFrame: { url: 'app://bundle/replacement' } },
      { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
    )
    expect(replacementResponse.kind).toBe('bootstrap')
    const replacement = replacementResponse.bootstrap
    sender.commitNavigation(sender.mainFrame)
    // Navigation retirement is authoritative asynchronous cleanup. Waiting for
    // its owned release is deterministic; a fixed microtask count is not.
    await awaitRendererRetirement(current.binding)

    expect(current.router.resources.has(String(outgoing.rendererLease.leaseId))).toBe(false)
    expect(current.router.resources.has(String(replacement.rendererLease.leaseId))).toBe(true)
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, replacement, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    await current.binding.destroy()
  })

  test.each([
    ['provisional cancellation', 'did-fail-provisional-load'],
    ['load failure', 'did-fail-load']
  ])('clears pending replacement state after a redirected main-frame %s', async (_failureKind, failureEvent) => {
    const current = createMainFixture()
    const sender = createSender('client-failed-navigation', 'window-failed-navigation', 'session-failed-navigation')
    await bootstrap(current, sender)

    sender.startNavigation()
    sender.redirectNavigation('app://bundle/redirected-failure')
    sender.failNavigation(failureEvent, 'app://bundle/redirected-failure')
    const admittedAfterFailure = await bootstrap(current, sender)

    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, admittedAfterFailure, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    expect(current.router.resources.has(String(admittedAfterFailure.rendererLease.leaseId))).toBe(true)
    await current.binding.destroy()
  })

  test('keeps a usable conservative retirement latch for ambiguous same-target failure pairs', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-superseded-navigation',
      'window-superseded-navigation',
      'session-superseded-navigation'
    )
    const firstRenderer = await bootstrap(current, sender)
    await bootstrap(current, sender)

    sender.startNavigation({ url: 'app://bundle/repeated-target' })
    sender.startNavigation({ url: 'app://bundle/repeated-target' })
    sender.failNavigation('did-fail-provisional-load', 'app://bundle/repeated-target')
    sender.failNavigation('did-fail-load', 'app://bundle/repeated-target')
    await expect(
      current.port.handler({ sender }, { kind: 'release', rendererLease: firstRenderer.rendererLease })
    ).resolves.toEqual({ kind: 'release', cleanup: released() })
    const outgoingLease = await bootstrap(current, sender)
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, outgoingLease, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-router.scan-ownership'
    })
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await awaitRendererRetirement(current.binding)

    expect(current.router.resources.has(String(outgoingLease.rendererLease.leaseId))).toBe(false)
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, outgoingLease, 2)), {
      code: 'ownership.denied',
      operation: 'electron-main-arbiter.renderer-registration'
    })
    await current.binding.destroy()
  })

  test('quiesces a committed old document before it can route, acknowledge, or receive another event', async () => {
    const scanStream = createControlledStream()
    const stopStarted = deferred()
    const stopResult = deferred()
    const current = createMainFixture({
      scan: jest.fn(async () => ({
        observations: scanStream,
        stop: jest.fn(async () => {
          stopStarted.resolve()
          const cleanup = await stopResult.promise
          scanStream.close()
          return cleanup
        })
      }))
    })
    const sender = createSender('client-committed-navigation', 'window-navigation', 'session-navigation')
    const renderer = await bootstrap(current, sender)
    const scan = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )

    sender.startNavigation()
    sender.commitNavigation({ processId: 11, routingId: 21 })
    scanStream.push({
      kind: 'terminal',
      reason: 'closed',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })
    await flushAsyncWork()
    await stopStarted.promise

    expect(sender.sent).toEqual([])
    const staleRoute = current.port.handler({ sender }, routeRequest(current, renderer, 2))
    const staleAcknowledgement = current.port.handler(
      { sender },
      { kind: 'event.ack', rendererLease: renderer.rendererLease, eventId: `event:${scan.payload.handle}` }
    )
    stopResult.resolve(released())
    await expectIpcFailure(staleRoute, { code: 'ownership.denied' })
    await expectIpcFailure(staleAcknowledgement, { code: 'ownership.denied' })
    await flushAsyncWork()
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('releases a bootstrap lease when WebContents is destroyed while router dispatch is pending', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-bootstrap-destroyed',
      'window-bootstrap-destroyed',
      'session-bootstrap-destroyed'
    )
    const dispatchReached = deferred()
    const dispatchResult = deferred()
    const originalDispatch = current.router.dispatch.bind(current.router)
    jest.spyOn(current.router, 'dispatch').mockImplementation(async (trusted, request) => {
      if (request.kind !== 'bootstrap') return originalDispatch(trusted, request)
      const response = await originalDispatch(trusted, request)
      dispatchReached.resolve()
      await dispatchResult.promise
      return response
    })

    const pendingBootstrap = current.port.handler(
      { sender },
      { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
    )
    await dispatchReached.promise
    sender.destroy()
    dispatchResult.resolve()

    await expectIpcFailure(pendingBootstrap, {
      code: 'lifecycle.invalid-state',
      operation: 'electron-main-binding.bootstrap-destroyed'
    })
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('drains an admitted bootstrap before binding destruction can report complete', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-bootstrap-binding-destroy',
      'window-bootstrap-binding-destroy',
      'session-bootstrap-binding-destroy'
    )
    const dispatchReached = deferred()
    const dispatchResult = deferred()
    const originalDispatch = current.router.dispatch.bind(current.router)
    jest.spyOn(current.router, 'dispatch').mockImplementation(async (trusted, request) => {
      if (request.kind !== 'bootstrap') return originalDispatch(trusted, request)
      const response = await originalDispatch(trusted, request)
      dispatchReached.resolve()
      await dispatchResult.promise
      return response
    })

    const pendingBootstrap = current.port.handler(
      { sender },
      { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }
    )
    await dispatchReached.promise
    let destructionSettled = false
    const destruction = current.binding.destroy().finally(() => {
      destructionSettled = true
    })
    await flushAsyncWork()
    expect(destructionSettled).toBe(false)

    dispatchResult.resolve()
    await expectIpcFailure(pendingBootstrap, {
      code: 'lifecycle.invalid-state',
      operation: 'electron-main-binding.lifecycle'
    })
    await expect(destruction).resolves.toEqual(released())
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
  })

  test('serializes same-WebContents bootstrap admission across changing frame and trust facts', async () => {
    const current = createMainFixture()
    const sender = createSender('client-bootstrap-old', 'window-bootstrap-shared', 'session-bootstrap-old')
    const firstDispatchReached = deferred()
    const firstDispatchResult = deferred()
    const originalDispatch = current.router.dispatch.bind(current.router)
    let bootstrapOrdinal = 0
    jest.spyOn(current.router, 'dispatch').mockImplementation(async (trusted, request) => {
      if (request.kind !== 'bootstrap') return originalDispatch(trusted, request)
      bootstrapOrdinal += 1
      const response = await originalDispatch(trusted, request)
      if (bootstrapOrdinal === 1) {
        firstDispatchReached.resolve()
        await firstDispatchResult.promise
      }
      return response
    })

    const oldBootstrap = current.port.handler({ sender }, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER })
    await firstDispatchReached.promise
    sender.mainFrame = Object.freeze({ processId: 11, routingId: 21 })
    sender.trusted = {
      authenticatedClientId: opaqueId('client-bootstrap-new', 'client', 'electron:client-bootstrap-new'),
      authenticatedWindowScope: 'window-bootstrap-shared',
      authenticatedSessionScope: 'session-bootstrap-new'
    }
    const newBootstrap = current.port.handler({ sender }, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER })
    firstDispatchResult.resolve()

    await expectIpcFailure(oldBootstrap, { code: 'ownership.denied' })
    await expect(newBootstrap).resolves.toMatchObject({
      kind: 'bootstrap',
      bootstrap: { renderer: { clientId: sender.trusted.authenticatedClientId } }
    })
    expect(current.router.resources).toHaveProperty('size', 1)
    expect(current.binding.renderers).toHaveProperty('size', 1)
    await current.binding.destroy()
  })

  test('quiesces every renderer before sequential binding teardown awaits the first release', async () => {
    const current = createMainFixture()
    const sender = createSender('client-binding-destroy', 'window-binding-destroy', 'session-binding-destroy')
    const firstRenderer = await bootstrap(current, sender)
    const secondRenderer = await bootstrap(current, sender)
    const firstReleaseReached = deferred()
    const firstReleaseResult = deferred()
    const originalReleaseRenderer = current.router.releaseRenderer.bind(current.router)
    jest.spyOn(current.router, 'releaseRenderer').mockImplementation(async (trusted, rendererLease) => {
      if (rendererLease.leaseId === firstRenderer.rendererLease.leaseId) {
        firstReleaseReached.resolve()
        await firstReleaseResult.promise
      }
      return originalReleaseRenderer(trusted, rendererLease)
    })

    const destruction = current.binding.destroy()
    await firstReleaseReached.promise
    await expect(
      current.binding.publish(String(secondRenderer.rendererLease.leaseId), {
        rendererLease: secondRenderer.rendererLease,
        eventId: 'event-during-binding-destroy',
        streamId: 'stream-during-binding-destroy',
        item: { kind: 'terminal', reason: 'binding-destroy' }
      })
    ).resolves.toBe('terminalized')
    expect(sender.sent).toEqual([])

    firstReleaseResult.resolve()
    await expect(destruction).resolves.toEqual(released())
    expect(current.binding.renderers).toHaveProperty('size', 0)
  })

  test('drains a retired old-identity lease before admitting changed trust on the same WebContents', async () => {
    const scanStream = createControlledStream()
    const stopResult = deferred()
    const current = createMainFixture({
      scan: jest.fn(async () => ({
        observations: scanStream,
        stop: jest.fn(async () => {
          const cleanup = await stopResult.promise
          scanStream.close()
          return cleanup
        })
      }))
    })
    const sender = createSender('client-old-trust', 'window-shared', 'session-old')
    const oldRenderer = await bootstrap(current, sender)
    await current.port.handler(
      { sender },
      commandRequest(current, oldRenderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )

    sender.mainFrame = Object.freeze({ processId: 11, routingId: 21 })
    sender.trusted = {
      authenticatedClientId: opaqueId('client-new-trust', 'client', 'electron:client-new-trust'),
      authenticatedWindowScope: 'window-shared',
      authenticatedSessionScope: 'session-new'
    }
    let replacementSettled = false
    const replacement = bootstrap(current, sender).finally(() => {
      replacementSettled = true
    })
    await flushAsyncWork()
    expect(replacementSettled).toBe(false)

    stopResult.resolve(released())
    const newRenderer = await replacement

    expect(newRenderer.renderer.clientId).toBe(sender.trusted.authenticatedClientId)
    expect(current.router.resources).toHaveProperty('size', 1)
    await current.binding.destroy()
  })

  test('rejects changed trust on an active WebContents document', async () => {
    const current = createMainFixture()
    const sender = createSender('client-active-old', 'window-active', 'session-active-old')
    await bootstrap(current, sender)
    sender.trusted = {
      authenticatedClientId: opaqueId('client-active-new', 'client', 'electron:client-active-new'),
      authenticatedWindowScope: 'window-active',
      authenticatedSessionScope: 'session-active-new'
    }

    await expect(bootstrap(current, sender)).rejects.toMatchObject({
      normalized: {
        code: 'ownership.denied',
        operation: 'electron-main-binding.sender-binding'
      }
    })
    expect(current.router.resources).toHaveProperty('size', 1)
    await current.binding.destroy()
  })

  test('snapshots host trust so in-place identity mutation cannot transfer an active lease', async () => {
    const current = createMainFixture()
    const sender = createSender('client-mutated-old', 'window-mutated', 'session-mutated-old')
    const renderer = await bootstrap(current, sender)
    sender.trusted.authenticatedClientId = opaqueId('client-mutated-new', 'client', 'electron:client-mutated-new')
    sender.trusted.authenticatedSessionScope = 'session-mutated-new'

    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, renderer, 1)), {
      code: 'ownership.denied',
      operation: 'electron-main-binding.sender-binding'
    })
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('does not attach a replacement renderer when destroy races retired-lease cleanup', async () => {
    const scanStream = createControlledStream()
    const stopResult = deferred()
    const current = createMainFixture({
      scan: jest.fn(async () => ({
        observations: scanStream,
        stop: jest.fn(async () => {
          const cleanup = await stopResult.promise
          scanStream.close()
          return cleanup
        })
      }))
    })
    const sender = createSender('client-destroy-race', 'window-destroy-race', 'session-destroy-race')
    const oldRenderer = await bootstrap(current, sender)
    await current.port.handler(
      { sender },
      commandRequest(current, oldRenderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )

    sender.mainFrame = Object.freeze({ processId: 11, routingId: 21 })
    const replacement = bootstrap(current, sender)
    const destruction = current.binding.destroy()
    stopResult.resolve(released())

    await expect(replacement).rejects.toMatchObject({
      normalized: {
        code: 'lifecycle.invalid-state',
        operation: 'electron-main-binding.lifecycle'
      }
    })
    await expect(destruction).resolves.toEqual(released())
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    expect(sender.destroyedListenerCount()).toBe(0)
    expect(sender.navigationListenerCount()).toBe(0)
    expect(sender.renderProcessGoneListenerCount()).toBe(0)
  })

  test('cancels a scheduled renderer-release retry when router teardown owns final cleanup', async () => {
    jest.useFakeTimers()
    try {
      const current = createMainFixture()
      const sender = createSender('client-retry-teardown', 'window-retry-teardown', 'session-retry-teardown')
      const renderer = await bootstrap(current, sender)
      const releaseFailure = failed('renderer-release')
      const releaseRenderer = jest.spyOn(current.router, 'releaseRenderer').mockResolvedValue(releaseFailure)
      jest.spyOn(current.router, 'destroy').mockResolvedValue(released())

      sender.mainFrame = Object.freeze({ processId: 11, routingId: 21 })
      const replacement = bootstrap(current, sender)
      await flushAsyncWork()
      expect(releaseRenderer).toHaveBeenCalledTimes(1)
      expect(jest.getTimerCount()).toBe(1)
      await expect(replacement).rejects.toMatchObject({
        normalized: {
          code: 'lifecycle.invalid-state',
          operation: 'electron-main-binding.renderer-release-required'
        }
      })

      await expect(current.binding.destroy()).resolves.toEqual(released())
      expect(current.binding.renderers).toHaveProperty('size', 0)
      expect(jest.getTimerCount()).toBe(0)
      jest.advanceTimersByTime(200)
      await flushAsyncWork()
      expect(releaseRenderer).toHaveBeenCalledTimes(2)
      expect(current.router.resources.has(String(renderer.rendererLease.leaseId))).toBe(true)
      expectConsoleError('[ElectronMainBleBinding] Renderer lifetime cleanup reported failures:', {
        rendererLeaseId: String(renderer.rendererLease.leaseId),
        cleanup: releaseFailure
      })
      expectConsoleError('[ElectronMainBleBinding] Renderer lifetime cleanup reported failures:', {
        rendererLeaseId: String(renderer.rendererLease.leaseId),
        cleanup: releaseFailure
      })
    } finally {
      jest.useRealTimers()
    }
  })

  test('retains exact operation cleanup debt without revoking the renderer when rollback fails', async () => {
    const disconnect = jest.fn(async () => released())
    const characteristics = Array.from({ length: 128 }, () => ({ path: characteristicPath() }))
    const database = {
      snapshot: jest.fn(async () => ({ characteristics }))
    }
    const connection = createConnection('peer-rollback-failure', database, disconnect)
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-rollback-failure', 'window-rollback-failure', 'session-rollback-failure')
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-rollback-failure' })
    )
    jest.spyOn(current.router, 'rollbackOperationResources').mockResolvedValue(failed('rollback'))

    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 2, 'gatt.discover', { connectionHandle: connected.payload.handle })
      ),
      {
        code: 'lifecycle.invalid-state',
        operation: 'electron-main-router.rollback-release-required'
      }
    )

    expect(disconnect).not.toHaveBeenCalled()
    expect(current.router.resources).toHaveProperty('size', 1)
    expect(current.binding.renderers).toHaveProperty('size', 1)
    await current.binding.destroy()
  })

  test('releases every renderer lease when the renderer process exits without destroying WebContents', async () => {
    const current = createMainFixture()
    const sender = createSender('client-renderer-gone', 'window-renderer-gone', 'session-renderer-gone')
    await bootstrap(current, sender)
    await bootstrap(current, sender)

    sender.renderProcessGone()
    await awaitRendererRetirement(current.binding)

    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    expect(sender.destroyedListenerCount()).toBe(0)
    expect(sender.navigationListenerCount()).toBe(0)
    expect(sender.renderProcessGoneListenerCount()).toBe(0)
    await current.binding.destroy()
  })

  test('removes every exact lease lifetime listener across repeated handoffs and binding teardown', async () => {
    const current = createMainFixture()
    const sender = createSender('client-listener-handoff', 'window-listener-handoff', 'session-listener-handoff')
    const releaseRenderer = jest.spyOn(current.router, 'releaseRenderer')

    for (let index = 0; index < 12; index += 1) {
      const renderer = await bootstrap(current, sender)
      expect(sender.destroyedListenerCount()).toBe(1)
      expect(sender.navigationListenerCount()).toBe(5)
      expect(sender.renderProcessGoneListenerCount()).toBe(1)
      await expect(
        current.port.handler({ sender }, { kind: 'release', rendererLease: renderer.rendererLease })
      ).resolves.toEqual({ kind: 'release', cleanup: released() })
      expect(sender.destroyedListenerCount()).toBe(0)
      expect(sender.navigationListenerCount()).toBe(0)
      expect(sender.renderProcessGoneListenerCount()).toBe(0)
    }

    await bootstrap(current, sender)
    expect(sender.destroyedListenerCount()).toBe(1)
    expect(sender.navigationListenerCount()).toBe(5)
    expect(sender.renderProcessGoneListenerCount()).toBe(1)
    await expect(current.binding.destroy()).resolves.toEqual(released())
    expect(sender.destroyedListenerCount()).toBe(0)
    expect(sender.navigationListenerCount()).toBe(0)
    expect(sender.renderProcessGoneListenerCount()).toBe(0)
    const releasesBeforeDestroyedEvent = releaseRenderer.mock.calls.length
    sender.destroy()
    await flushAsyncWork()
    expect(releaseRenderer).toHaveBeenCalledTimes(releasesBeforeDestroyedEvent)
  })

  test('releases the exact renderer lease when terminal delivery quota is exhausted', async () => {
    const streams = Array.from({ length: 9 }, () => createControlledStream())
    const stops = streams.map(stream =>
      jest.fn(async () => {
        stream.close()
        return released()
      })
    )
    let nextScan = 0
    const current = createMainFixture({
      scan: jest.fn(async () => {
        const index = nextScan
        nextScan += 1
        return { observations: streams[index], stop: stops[index] }
      })
    })
    const sender = createSender('client-terminal-quota', 'window-terminal-quota', 'session-terminal-quota')
    const renderer = await bootstrap(current, sender)

    for (let index = 0; index < streams.length; index += 1) {
      await current.port.handler(
        { sender },
        commandRequest(current, renderer, index + 1, 'scan.start', {
          serviceUuids: [],
          manufacturerData: [],
          localNamePrefix: null,
          deadline: null
        })
      )
      streams[index].push({
        kind: 'terminal',
        reason: 'closed',
        droppedItems: 0,
        droppedBytes: 0,
        replacedItems: 0
      })
      await flushAsyncWork()
    }
    await new Promise(resolve => setImmediate(resolve))
    await flushAsyncWork()

    expect(sender.sent.filter(({ event }) => event.item.kind === 'terminal')).toHaveLength(8)
    for (const stop of stops) {
      expect(stop).toHaveBeenCalledTimes(1)
    }
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    expectConsoleError('[ElectronMainBleBinding] Renderer event budget exhausted:', {
      rendererLeaseId: 'renderer-lease-1',
      streamId: 'scan-9',
      terminal: true
    })
    await expectIpcFailure(current.port.handler({ sender }, routeRequest(current, renderer, 20)), {
      code: 'ownership.denied',
      operation: 'electron-main-arbiter.renderer-registration'
    })

    await current.binding.destroy()
  })

  test('copies renderer binary input, forwards bounded events, and releases the preload subscription', async () => {
    const listeners = []
    let capturedEnvelope = null
    const bootstrap = {
      attachment: attachment(),
      attachmentId: opaqueId('renderer-attachment', 'attachment', 'renderer'),
      versions: {
        ...versions(),
        ipcProtocol: negotiated('ipc-protocol')
      },
      capabilities: emptyCapabilitySnapshot(attachment()),
      renderer: {
        clientId: opaqueId('renderer-client', 'client', 'renderer:client'),
        windowScope: 'renderer-window',
        sessionScope: 'renderer-session'
      },
      rendererLease: rendererLease('renderer-client')
    }
    const transport = {
      async invoke(request) {
        if (request.kind === 'bootstrap') {
          return { kind: 'bootstrap', bootstrap }
        }
        if (request.kind === 'release') {
          return { kind: 'release', cleanup: { state: 'released', failures: [] } }
        }
        capturedEnvelope = request.envelope
        return { kind: 'route', payload: { accepted: true } }
      },
      async acknowledge() {
        return { kind: 'event.ack' }
      },
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      },
      rendererLease: rendererLease('retry-client')
    }
    const client = new ElectronRendererBleClient(transport)
    const bytes = new Uint8Array([1, 2, 3])
    await expect(
      client.request({ command: 'gatt.write', payload: { mode: 'with-response' }, binaryPayload: bytes, signal: null })
    ).resolves.toMatchObject({ payload: { accepted: true } })
    bytes[0] = 99
    expect([...capturedEnvelope.binaryPayload]).toEqual([1, 2, 3])

    listeners[0]({
      rendererLease: bootstrap.rendererLease,
      eventId: 'event-1',
      streamId: 'subscription-1',
      item: { kind: 'value', value: new Uint8Array([7]) }
    })
    const iterator = client.events[Symbol.asyncIterator]()
    await expect(iterator.next()).resolves.toMatchObject({ done: false, value: { kind: 'value' } })
    await expect(client.destroy()).resolves.toEqual({ state: 'released', failures: [] })
    expect(listeners).toEqual([])
  })

  test.each([
    ['wrong flag', { kind: 'terminal', reason: 'source-failed', terminalEvidenceStageFailed: false }],
    ['wrong kind', { kind: 'value', value: {}, terminalEvidenceStageFailed: true }],
    ['wrong reason', { kind: 'terminal', reason: 'closed', terminalEvidenceStageFailed: true }],
    [
      'receipt evidence',
      {
        kind: 'terminal',
        reason: 'source-failed',
        terminalEvidenceStageFailed: true,
        evidence: { ref: 'forged', byteLength: 1, digest: '0'.repeat(64), formatVersion: 1, durability: 'committed' }
      }
    ]
  ])('rejects authenticated terminal-evidence staging wire with %s', async (_label, item) => {
    const listeners = []
    const bootstrap = rendererBootstrap(`malformed-stage-failure-${_label}`)
    const transport = {
      invoke: async request =>
        request.kind === 'bootstrap'
          ? { kind: 'bootstrap', bootstrap }
          : request.kind === 'release'
            ? { kind: 'release', cleanup: released() }
            : { kind: 'route', payload: {} },
      acknowledge: async () => ({ kind: 'event.ack' }),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    await client.initialize()
    listeners[0]({ rendererLease: bootstrap.rendererLease, eventId: 'malformed-stage', streamId: 'scan', item })

    await expect(client.events[Symbol.asyncIterator]().next()).resolves.toMatchObject({
      value: {
        kind: 'terminal',
        reason: 'source-failed',
        error: { code: 'protocol.malformed', operation: 'electron-renderer.terminal-evidence-stage-failure-wire' }
      }
    })
    await expect(client.destroy()).resolves.toEqual(released())
  })

  test('preserves a complete rich advertisement observation through the renderer IPC boundary', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest.fn(async () => {
      scanStream.close()
      return released()
    })
    const current = createMainFixture({ scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop })) })
    const sender = createSender('client-rich-advertisement', 'window-rich-advertisement', 'session-rich-advertisement')
    const renderer = await bootstrap(current, sender)
    const scan = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )
    const present = (value, provenance = 'observed') => ({ state: 'present', value, provenance })
    const unavailable = reason => ({ state: 'unavailable', reason, provenance: 'not-provided' })
    scanStream.push({
      kind: 'value',
      value: {
        device: {
          id: 'peer-rich-advertisement',
          backendInstanceId: 'electron-backend',
          scope: 'backend',
          stableAcrossRestarts: false,
          address: { value: 'peer-rich-advertisement', type: 'opaque' }
        },
        provenance: 'platform-raw',
        sourceTimestamp: unavailable('platform-clock-not-provided'),
        receivedAtMonotonicMs: 99,
        ingressOrdinal: 7,
        scanSessionId: 'scan-rich-advertisement',
        localName: present('Rich beacon'),
        rssi: present(-47),
        txPower: present(-8),
        connectable: present(true),
        appearance: present(961),
        serviceUuids: present(['0000180d-0000-1000-8000-00805f9b34fb']),
        solicitedServiceUuids: present(['0000180f-0000-1000-8000-00805f9b34fb']),
        overflowServiceUuids: unavailable('platform-does-not-report-overflow'),
        serviceData: present([{ serviceUuid: '0000180d-0000-1000-8000-00805f9b34fb', value: new Uint8Array([1, 2]) }]),
        manufacturerData: present([{ companyIdentifier: 76, value: new Uint8Array([3, 4]) }]),
        rawRecord: present(new Uint8Array([5, 6])),
        scanResponseRecord: unavailable('scan-response-not-observed')
      }
    })
    await flushAsyncWork()
    const event = sender.sent.find(({ event: candidate }) => candidate.streamId === scan.payload.handle)
    expect(event.event.item).toMatchObject({ kind: 'value' })
    expect(event.event.item.value).toMatchObject({
      txPower: { state: 'present', value: -8, provenance: 'observed' },
      connectable: { state: 'present', value: true, provenance: 'observed' },
      appearance: { state: 'present', value: 961, provenance: 'observed' },
      solicitedServiceUuids: { state: 'present', provenance: 'observed' },
      overflowServiceUuids: { state: 'unavailable', reason: 'platform-does-not-report-overflow' },
      serviceData: { state: 'present', provenance: 'observed' },
      manufacturerData: { state: 'present', provenance: 'observed' },
      rawRecord: { state: 'present', provenance: 'observed' },
      scanResponseRecord: { state: 'unavailable', reason: 'scan-response-not-observed' }
    })
    expect([...event.event.item.value.serviceData.value[0].value]).toEqual([1, 2])
    expect([...event.event.item.value.manufacturerData.value[0].value]).toEqual([3, 4])
    expect([...event.event.item.value.rawRecord.value]).toEqual([5, 6])
    await current.binding.destroy()
  })

  test('disconnects only the selected connection descendants when two databases and subscriptions are live', async () => {
    const streamA = createControlledStream()
    const streamB = createControlledStream()
    const subscriptionA = {
      values: streamA,
      remove: jest.fn(async () => {
        streamA.close()
        return released()
      })
    }
    const subscriptionB = {
      values: streamB,
      remove: jest.fn(async () => {
        streamB.close()
        return released()
      })
    }
    const disconnectA = jest.fn(async () => released())
    const disconnectB = jest.fn(async () => released())
    const connectionA = createConnection('peer-a', createDatabase(subscriptionA), disconnectA)
    const connectionB = createConnection('peer-b', createDatabase(subscriptionB), disconnectB)
    const current = createMainFixture({
      connect: jest.fn(async peerId => (peerId === 'peer-a' ? connectionA : connectionB))
    })
    const sender = createSender('client-owner', 'window-owner', 'session-owner')
    const renderer = await bootstrap(current, sender)

    const connectionAResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-a' })
    )
    const connectionBResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.connect', { peerId: 'peer-b' })
    )
    const databaseAResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.discover', { connectionHandle: connectionAResponse.payload.handle })
    )
    const databaseBResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 4, 'gatt.discover', { connectionHandle: connectionBResponse.payload.handle })
    )
    const subscriptionAResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 5, 'gatt.subscribe', {
        databaseHandle: databaseAResponse.payload.handle,
        characteristicHandle: databaseAResponse.payload.characteristics[0].handle
      })
    )
    const subscriptionBResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 6, 'gatt.subscribe', {
        databaseHandle: databaseBResponse.payload.handle,
        characteristicHandle: databaseBResponse.payload.characteristics[0].handle
      })
    )

    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 7, 'connection.disconnect', {
          connectionHandle: connectionAResponse.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released' } })
    expect(subscriptionA.remove).toHaveBeenCalledTimes(1)
    expect(subscriptionB.remove).not.toHaveBeenCalled()
    expect(disconnectA).toHaveBeenCalledTimes(1)
    expect(disconnectB).not.toHaveBeenCalled()

    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 8, 'gatt.unsubscribe', {
          subscriptionHandle: subscriptionBResponse.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released' } })
    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 9, 'connection.disconnect', {
          connectionHandle: connectionBResponse.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released' } })
    expect(disconnectB).toHaveBeenCalledTimes(1)
    expect(subscriptionAResponse.payload.handle).toMatch(/^subscription-/)
    await current.binding.destroy()
  })

  test('P1-05 rejects an invalid GATT deliveryMode instead of silently dropping it', async () => {
    const subscription = { values: createControlledStream(), remove: jest.fn(async () => released()) }
    const current = createMainFixture({
      connect: jest.fn(async () => createConnection('peer-delivery', createDatabase(subscription)))
    })
    const sender = createSender('client-delivery', 'window-delivery', 'session-delivery')
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-delivery' })
    )
    const discovered = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.discover', { connectionHandle: connected.payload.handle })
    )
    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'gatt.subscribe', {
          databaseHandle: discovered.payload.handle,
          characteristicHandle: discovered.payload.characteristics[0].handle,
          deliveryMode: 'typo'
        })
      )
    ).resolves.toMatchObject({ kind: 'failure', error: { code: 'argument.invalid' } })
    await current.binding.destroy()
  })

  test('retires the prior main-process database handle on explicit rediscovery', async () => {
    const firstDatabase = createDatabase()
    const secondDatabase = createDatabase()
    const connection = createConnection(
      'peer-rediscovery',
      firstDatabase,
      jest.fn(async () => released()),
      createConnectionLifecycleStream(),
      secondDatabase
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-rediscovery', 'window-rediscovery', 'session-rediscovery')
    const renderer = await bootstrap(current, sender)

    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-rediscovery' })
    )
    const first = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.discover', { connectionHandle: connected.payload.handle })
    )
    const second = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.discover', {
        connectionHandle: connected.payload.handle,
        rediscoveryReason: 'manual-rediscovery'
      })
    )

    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    expect(connection.rediscoverGatt).toHaveBeenCalledWith(expect.any(Object), 'manual-rediscovery')
    expect(resources.databases.has(first.payload.handle)).toBe(false)
    expect(resources.databases.has(second.payload.handle)).toBe(true)
    await current.binding.destroy()
  })

  test.each([
    ['peer-link-loss', 'lost'],
    ['adapter-loss', 'lost'],
    ['backend-restart', 'lost']
  ])('forwards one generation-bound %s lifecycle invalidation and its terminal', async (cause, expectedCurrent) => {
    const lifecycleStream = createConnectionLifecycleStream()
    const connection = createConnection(
      'peer-lifecycle',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      lifecycleStream
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-lifecycle', 'window-lifecycle', 'session-lifecycle')
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle' })
    )
    const subscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: 'connection-events-lifecycle-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, sender, renderer, 3, subscribed.payload.handle)

    const lifecycle = connectionLifecycleEvent(current, connection, cause)
    lifecycleStream.push({ kind: 'value', value: lifecycle })
    lifecycleStream.push({
      kind: 'terminal',
      reason: 'connection-lost',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })
    await flushAsyncWork()

    const streamEvents = sender.sent.filter(({ event }) => event.streamId === subscribed.payload.handle)
    expect(streamEvents.filter(({ event }) => event.item.kind === 'value')).toHaveLength(1)
    expect(streamEvents[0].event.item).toMatchObject({
      kind: 'value',
      value: {
        kind: 'connection-lifecycle',
        schemaVersion: 2,
        connectionId: connection.connectionId,
        connectionGeneration: connection.connectionGeneration,
        cause,
        current: expectedCurrent
      }
    })
    expect(streamEvents.filter(({ event }) => event.item.kind === 'terminal')).toHaveLength(1)
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .connectionEventSubscriptions.has(subscribed.payload.handle)
    ).toBe(false)
    await current.binding.destroy()
  })

  test('holds terminal-first and more-than-buffer-capacity lifecycle records until renderer admission is ready', async () => {
    const lifecycleStream = createConnectionLifecycleStream()
    const connection = createConnection(
      'peer-lifecycle-admission',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      lifecycleStream
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender(
      'client-lifecycle-admission',
      'window-lifecycle-admission',
      'session-lifecycle-admission'
    )
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-admission' })
    )
    const streamHandle = 'connection-events-admission-1'
    const subscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: streamHandle,
        deadline: null
      })
    )
    expect(subscribed).toMatchObject({ kind: 'route', payload: { handle: streamHandle } })

    for (let sequence = 1; sequence <= 10; sequence += 1) {
      lifecycleStream.push({
        kind: 'value',
        value: { ...connectionLifecycleEvent(current, connection, 'backend-transition'), sequence }
      })
    }
    lifecycleStream.push({
      kind: 'terminal',
      reason: 'connection-lost',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })
    await flushAsyncWork()
    expect(sender.sent.filter(({ event }) => event.streamId === streamHandle)).toEqual([])

    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'connection.events.ready', {
          connectionEventsHandle: streamHandle,
          deadline: null
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'ready' } })
    await flushAsyncWork()
    await new Promise(resolve => setImmediate(resolve))
    await flushAsyncWork()

    const delivered = sender.sent.filter(({ event }) => event.streamId === streamHandle)
    expect(delivered.filter(({ event }) => event.item.kind === 'value')).toHaveLength(10)
    expect(delivered.filter(({ event }) => event.item.kind === 'terminal')).toHaveLength(1)
    expect(delivered.at(-1).event.item).toMatchObject({ kind: 'terminal', reason: 'connection-lost' })
    await current.binding.destroy()
  })

  test('maps oversized and renderer-backpressure lifecycle terminals into renderer-supported reasons', async () => {
    const oversizedStream = createConnectionLifecycleStream()
    const backpressureStream = createConnectionLifecycleStream()
    const sourceFailureStream = createConnectionLifecycleStream()
    const oversizedConnection = createConnection(
      'peer-lifecycle-oversized',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      oversizedStream
    )
    const backpressureConnection = createConnection(
      'peer-lifecycle-backpressure',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      backpressureStream
    )
    const sourceFailureConnection = createConnection(
      'peer-lifecycle-source-failed',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      sourceFailureStream
    )
    const current = createMainFixture({
      connect: jest.fn(async peerId => {
        if (peerId === 'peer-lifecycle-oversized') {
          return oversizedConnection
        }
        if (peerId === 'peer-lifecycle-backpressure') {
          return backpressureConnection
        }
        return sourceFailureConnection
      })
    })
    const sender = createSender(
      'client-lifecycle-terminal-map',
      'window-lifecycle-terminal-map',
      'session-lifecycle-terminal-map'
    )
    const renderer = await bootstrap(current, sender)
    const oversizedConnected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-oversized' })
    )
    const oversizedSubscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: oversizedConnected.payload.handle,
        connectionEventsHandle: 'connection-events-oversized-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, sender, renderer, 3, oversizedSubscribed.payload.handle)
    const oversizedEvent = connectionLifecycleEvent(current, oversizedConnection, 'backend-transition')
    oversizedStream.push({
      kind: 'value',
      value: {
        ...oversizedEvent,
        attachment: {
          ...oversizedEvent.attachment,
          adapter: { ...oversizedEvent.attachment.adapter, limitations: ['x'.repeat(8192)] }
        }
      }
    })
    await flushAsyncWork()
    expectConsoleError(
      '[ElectronConnectionEventStreamRegistry] Lifecycle event exceeded the configured IPC message limit:',
      {
        handle: oversizedSubscribed.payload.handle
      }
    )
    expect(
      sender.sent.find(
        ({ event }) => event.streamId === oversizedSubscribed.payload.handle && event.item.kind === 'terminal'
      ).event.item
    ).toEqual({
      kind: 'terminal',
      reason: 'overflow',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })

    const backpressureConnected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 4, 'connection.connect', { peerId: 'peer-lifecycle-backpressure' })
    )
    const backpressureSubscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 5, 'connection.events.subscribe', {
        connectionHandle: backpressureConnected.payload.handle,
        connectionEventsHandle: 'connection-events-backpressure-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, sender, renderer, 6, backpressureSubscribed.payload.handle)
    await current.router.terminateStream(
      renderer.rendererLease,
      backpressureSubscribed.payload.handle,
      'renderer-backpressure'
    )
    expect(
      sender.sent.find(
        ({ event }) => event.streamId === backpressureSubscribed.payload.handle && event.item.kind === 'terminal'
      ).event.item
    ).toEqual({
      kind: 'terminal',
      reason: 'source-failed',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })

    const sourceFailureConnected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 7, 'connection.connect', { peerId: 'peer-lifecycle-source-failed' })
    )
    const sourceFailureSubscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 8, 'connection.events.subscribe', {
        connectionHandle: sourceFailureConnected.payload.handle,
        connectionEventsHandle: 'connection-events-source-failed-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, sender, renderer, 9, sourceFailureSubscribed.payload.handle)
    sourceFailureStream.close()
    await flushAsyncWork()
    expectConsoleError('[ElectronConnectionEventStreamRegistry] Lifecycle stream ended without a terminal item:', {
      handle: sourceFailureSubscribed.payload.handle
    })
    expect(
      sender.sent.find(
        ({ event }) => event.streamId === sourceFailureSubscribed.payload.handle && event.item.kind === 'terminal'
      ).event.item
    ).toEqual({
      kind: 'terminal',
      reason: 'source-failed',
      droppedItems: 0,
      droppedBytes: 0,
      replacedItems: 0
    })
    await current.binding.destroy()
  })

  test('quarantines stale lifecycle generations, enforces renderer ownership, and detaches on unsubscribe', async () => {
    const lifecycleStream = createConnectionLifecycleStream()
    const disconnect = jest.fn(async () => released())
    const connection = createConnection(
      'peer-lifecycle-ownership',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      disconnect,
      lifecycleStream
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const senderA = createSender('client-lifecycle-a', 'window-lifecycle-a', 'session-lifecycle-a')
    const senderB = createSender('client-lifecycle-b', 'window-lifecycle-b', 'session-lifecycle-b')
    const rendererA = await bootstrap(current, senderA)
    const rendererB = await bootstrap(current, senderB)
    const connected = await current.port.handler(
      { sender: senderA },
      commandRequest(current, rendererA, 1, 'connection.connect', { peerId: 'peer-lifecycle-ownership' })
    )
    const subscribed = await current.port.handler(
      { sender: senderA },
      commandRequest(current, rendererA, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: 'connection-events-ownership-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, senderA, rendererA, 3, subscribed.payload.handle)

    await expectIpcFailure(
      current.port.handler(
        { sender: senderB },
        commandRequest(current, rendererB, 1, 'connection.events.subscribe', {
          connectionHandle: connected.payload.handle,
          connectionEventsHandle: 'connection-events-ownership-2',
          deadline: null
        })
      ),
      { code: 'ownership.denied', operation: 'electron-main-router.connection-ownership' }
    )

    lifecycleStream.push({
      kind: 'value',
      value: {
        ...connectionLifecycleEvent(current, connection, 'backend-transition'),
        connectionGeneration: 'stale-connection-generation'
      }
    })
    lifecycleStream.push({ kind: 'value', value: connectionLifecycleEvent(current, connection, 'backend-transition') })
    await flushAsyncWork()
    const deliveredValues = senderA.sent.filter(
      ({ event }) => event.streamId === subscribed.payload.handle && event.item.kind === 'value'
    )
    expect(deliveredValues).toHaveLength(1)
    expect(deliveredValues[0].event.item.value.connectionGeneration).toBe(connection.connectionGeneration)
    expectConsoleInfo('[ElectronConnectionEventStreamRegistry] Stale lifecycle event quarantined:', {
      handle: subscribed.payload.handle,
      connectionId: connection.connectionId,
      connectionGeneration: connection.connectionGeneration
    })

    await expect(
      current.port.handler(
        { sender: senderA },
        commandRequest(current, rendererA, 4, 'connection.events.unsubscribe', {
          connectionEventsHandle: subscribed.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released' } })
    expect(lifecycleStream.returnCount()).toBe(1)
    expect(
      current.router.resources
        .get(String(rendererA.rendererLease.leaseId))
        .connectionEventSubscriptions.has(subscribed.payload.handle)
    ).toBe(false)

    lifecycleStream.push({ kind: 'value', value: connectionLifecycleEvent(current, connection, 'peer-link-loss') })
    await flushAsyncWork()
    expect(
      senderA.sent.filter(({ event }) => event.streamId === subscribed.payload.handle && event.item.kind === 'value')
    ).toHaveLength(1)
    expect(disconnect).not.toHaveBeenCalled()
    await current.binding.destroy()
  })

  test('rejects a renderer lifecycle stream identifier that collides with a main-issued scan stream', async () => {
    let lifecycleIteratorCount = 0
    const lifecycleSource = {
      [Symbol.asyncIterator]() {
        lifecycleIteratorCount += 1
        return createConnectionLifecycleStream()[Symbol.asyncIterator]()
      }
    }
    const connection = createConnection(
      'peer-lifecycle-stream-id-collision',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      lifecycleSource
    )
    const current = createMainFixture({
      connect: jest.fn(async () => connection),
      scan: jest.fn(async () => ({ observations: createControlledStream(), stop: jest.fn(async () => released()) }))
    })
    const sender = createSender(
      'client-lifecycle-stream-id-collision',
      'window-lifecycle-stream-id-collision',
      'session-lifecycle-stream-id-collision'
    )
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-stream-id-collision' })
    )
    const scan = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )

    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'connection.events.subscribe', {
          connectionHandle: connected.payload.handle,
          connectionEventsHandle: scan.payload.handle,
          deadline: null
        })
      ),
      { code: 'argument.invalid', operation: 'electron-main-router.connection-events-handle' }
    )
    expect(lifecycleIteratorCount).toBe(0)
    await current.binding.destroy()
  })

  test('admits one exclusive lifecycle iterator per renderer connection without allocating a competing consumer', async () => {
    const lifecycleStream = createConnectionLifecycleStream()
    let iteratorCount = 0
    const lifecycleSource = {
      [Symbol.asyncIterator]() {
        iteratorCount += 1
        return lifecycleStream[Symbol.asyncIterator]()
      }
    }
    const connection = createConnection(
      'peer-lifecycle-exclusive',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      lifecycleSource
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender(
      'client-lifecycle-exclusive',
      'window-lifecycle-exclusive',
      'session-lifecycle-exclusive'
    )
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-exclusive' })
    )
    const first = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: 'connection-events-exclusive-1',
        deadline: null
      })
    )

    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'connection.events.subscribe', {
          connectionHandle: connected.payload.handle,
          connectionEventsHandle: 'connection-events-exclusive-2',
          deadline: null
        })
      ),
      { code: 'lifecycle.invalid-state', operation: 'electron-connection-events.exclusive-consumer' }
    )
    expect(iteratorCount).toBe(1)
    expect(
      current.router.resources.get(String(renderer.rendererLease.leaseId)).connectionEventSubscriptions
    ).toHaveProperty('size', 1)

    await readyConnectionEvents(current, sender, renderer, 4, first.payload.handle)
    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 5, 'connection.events.unsubscribe', {
          connectionEventsHandle: first.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released' } })
    await current.binding.destroy()
  })

  test('uses renderer lifecycle cleanup to detach connection event consumers before destroying their connection', async () => {
    const lifecycleStream = createConnectionLifecycleStream()
    const disconnect = jest.fn(async () => released())
    const connection = createConnection(
      'peer-lifecycle-destroy',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      disconnect,
      lifecycleStream
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-lifecycle-destroy', 'window-lifecycle-destroy', 'session-lifecycle-destroy')
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-destroy' })
    )
    const subscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: 'connection-events-destroy-1',
        deadline: null
      })
    )
    await readyConnectionEvents(current, sender, renderer, 3, subscribed.payload.handle)

    sender.destroy()
    await flushAsyncWork()
    await new Promise(resolve => setImmediate(resolve))
    await flushAsyncWork()

    expect(lifecycleStream.returnCount()).toBe(1)
    expect(disconnect).toHaveBeenCalledTimes(1)
    expect(current.router.resources).toHaveProperty('size', 0)
    expect(current.binding.renderers).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('decodes the versioned connection lifecycle stream in the renderer and quarantines stale deliveries', async () => {
    const listeners = []
    const currentAttachment = attachment()
    const bootstrapValue = {
      attachment: currentAttachment,
      attachmentId: currentAttachment.attachmentId,
      versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
      capabilities: emptyCapabilitySnapshot(currentAttachment),
      renderer: {
        clientId: opaqueId('renderer-lifecycle-client', 'client', 'renderer:lifecycle'),
        windowScope: 'renderer-lifecycle-window',
        sessionScope: 'renderer-lifecycle-session'
      },
      rendererLease: rendererLease('renderer-lifecycle-client')
    }
    const transport = {
      invoke: jest.fn(async request => {
        if (request.kind === 'bootstrap') {
          return { kind: 'bootstrap', bootstrap: bootstrapValue }
        }
        if (request.kind === 'release') {
          return { kind: 'release', cleanup: released() }
        }
        if (request.envelope.command === 'connection.events.subscribe') {
          return {
            kind: 'route',
            payload: {
              handle: request.envelope.payload.connectionEventsHandle,
              connectionId: 'connection-renderer',
              connectionGeneration: 'generation-renderer',
              ownerLeaseId: 'owner-renderer',
              eventSchemaVersion: 2
            }
          }
        }
        if (request.envelope.command === 'connection.events.ready') {
          return { kind: 'route', payload: { state: 'ready' } }
        }
        return { kind: 'route', payload: { state: 'released', failureCount: 0 } }
      }),
      acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    const subscription = await client.subscribeConnectionEvents('connection-handle-renderer')
    listeners[0]({
      rendererLease: bootstrapValue.rendererLease,
      eventId: 'stale-lifecycle-event',
      streamId: 'connection-events-client-1',
      item: {
        kind: 'value',
        value: {
          kind: 'connection-lifecycle',
          schemaVersion: 2,
          attachment: currentAttachment,
          attachmentId: currentAttachment.attachmentId,
          peerId: 'peer-renderer',
          connectionId: 'connection-renderer',
          connectionGeneration: 'stale-generation',
          ownerLeaseId: 'owner-renderer',
          sequence: 2,
          backendIngressOrdinal: 3,
          previous: 'connected',
          current: 'lost',
          cause: 'adapter-loss'
        }
      }
    })
    listeners[0]({
      rendererLease: bootstrapValue.rendererLease,
      eventId: 'current-lifecycle-event',
      streamId: 'connection-events-client-1',
      item: {
        kind: 'value',
        value: {
          kind: 'connection-lifecycle',
          schemaVersion: 2,
          attachment: currentAttachment,
          attachmentId: currentAttachment.attachmentId,
          peerId: 'peer-renderer',
          connectionId: 'connection-renderer',
          connectionGeneration: 'generation-renderer',
          ownerLeaseId: 'owner-renderer',
          sequence: 3,
          backendIngressOrdinal: 4,
          previous: 'connected',
          current: 'lost',
          cause: 'backend-restart'
        }
      }
    })
    const iterator = subscription.events[Symbol.asyncIterator]()
    await expect(iterator.next()).resolves.toMatchObject({
      done: false,
      value: { kind: 'value', value: { cause: 'backend-restart', connectionGeneration: 'generation-renderer' } }
    })
    expectConsoleInfo('[ElectronRendererBleClient] Stale connection lifecycle event quarantined:', {
      streamId: 'connection-events-client-1',
      connectionId: 'connection-renderer',
      connectionGeneration: 'stale-generation'
    })
    await expect(subscription.unsubscribe()).resolves.toEqual({ state: 'released', failureCount: 0 })
    expect(transport.invoke).toHaveBeenLastCalledWith(
      expect.objectContaining({
        kind: 'route',
        envelope: expect.objectContaining({
          command: 'connection.events.unsubscribe',
          payload: { connectionEventsHandle: 'connection-events-client-1' }
        })
      })
    )
    await client.destroy()
  })

  test('retains and acknowledges a terminal-first lifecycle event delivered while readiness is in flight', async () => {
    const listeners = []
    const bootstrapValue = rendererBootstrap('renderer-terminal-first')
    let streamHandle = null
    const transport = {
      invoke: jest.fn(async request => {
        if (request.kind === 'bootstrap') {
          return { kind: 'bootstrap', bootstrap: bootstrapValue }
        }
        if (request.kind === 'release') {
          return { kind: 'release', cleanup: released() }
        }
        if (request.envelope.command === 'connection.events.subscribe') {
          streamHandle = request.envelope.payload.connectionEventsHandle
          return {
            kind: 'route',
            payload: {
              handle: streamHandle,
              connectionId: 'connection-terminal-first',
              connectionGeneration: 'generation-terminal-first',
              eventSchemaVersion: 2
            }
          }
        }
        if (request.envelope.command === 'connection.events.ready') {
          listeners[0]({
            rendererLease: bootstrapValue.rendererLease,
            eventId: 'terminal-first-event',
            streamId: streamHandle,
            item: {
              kind: 'terminal',
              reason: 'overflow',
              droppedItems: 1,
              droppedBytes: 128,
              replacedItems: 0
            }
          })
          return { kind: 'route', payload: { state: 'ready' } }
        }
        return { kind: 'route', payload: { state: 'released', failureCount: 0 } }
      }),
      acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    const subscription = await client.subscribeConnectionEvents('connection-handle-terminal-first')
    const iterator = subscription.events[Symbol.asyncIterator]()
    await expect(iterator.next()).resolves.toMatchObject({
      done: false,
      value: { kind: 'terminal', reason: 'overflow' }
    })
    await flushAsyncWork()
    expect(transport.acknowledge).toHaveBeenCalledWith(bootstrapValue.rendererLease, 'terminal-first-event')
    await client.destroy()
  })

  test('decodes every synthetic lifecycle terminal mapping with its required counters in the renderer', async () => {
    const listeners = []
    const bootstrapValue = rendererBootstrap('renderer-synthetic-lifecycle-terminals')
    const transport = {
      invoke: jest.fn(async request => {
        if (request.kind === 'bootstrap') {
          return { kind: 'bootstrap', bootstrap: bootstrapValue }
        }
        if (request.kind === 'release') {
          return { kind: 'release', cleanup: released() }
        }
        if (request.envelope.command === 'connection.events.subscribe') {
          return {
            kind: 'route',
            payload: {
              handle: request.envelope.payload.connectionEventsHandle,
              connectionId: 'connection-synthetic-terminal',
              connectionGeneration: 'generation-synthetic-terminal',
              eventSchemaVersion: 2
            }
          }
        }
        return { kind: 'route', payload: { state: 'ready' } }
      }),
      acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    const syntheticMappings = [
      ['overflow', 'overflow'],
      ['source-failed', 'source-failed'],
      ['renderer-backpressure', 'source-failed']
    ]

    for (const [mapping, expectedReason] of syntheticMappings) {
      const subscription = await client.subscribeConnectionEvents(`connection-handle-${mapping}`)
      listeners[0]({
        rendererLease: bootstrapValue.rendererLease,
        eventId: `synthetic-terminal-${mapping}`,
        streamId: subscription.handle,
        item: {
          kind: 'terminal',
          reason: expectedReason,
          droppedItems: 0,
          droppedBytes: 0,
          replacedItems: 0
        }
      })
      await expect(subscription.events[Symbol.asyncIterator]().next()).resolves.toMatchObject({
        done: false,
        value: { kind: 'terminal', reason: expectedReason }
      })
    }
    await client.destroy()
  })

  test('retries remote lifecycle detach after a malformed admission response before allowing a clean resubscription', async () => {
    jest.useFakeTimers()
    try {
      const listeners = []
      const bootstrapValue = rendererBootstrap('renderer-admission-detach-retry')
      let subscribeCount = 0
      let detachCount = 0
      const transport = {
        invoke: jest.fn(async request => {
          if (request.kind === 'bootstrap') {
            return { kind: 'bootstrap', bootstrap: bootstrapValue }
          }
          if (request.kind === 'release') {
            return { kind: 'release', cleanup: released() }
          }
          if (request.envelope.command === 'connection.events.subscribe') {
            subscribeCount += 1
            return {
              kind: 'route',
              payload:
                subscribeCount === 1
                  ? {
                      handle: request.envelope.payload.connectionEventsHandle,
                      connectionId: 'connection-admission-retry',
                      connectionGeneration: 'generation-admission-retry',
                      eventSchemaVersion: 1
                    }
                  : {
                      handle: request.envelope.payload.connectionEventsHandle,
                      connectionId: 'connection-admission-retry',
                      connectionGeneration: 'generation-admission-retry',
                      eventSchemaVersion: 2
                    }
            }
          }
          if (request.envelope.command === 'connection.events.unsubscribe') {
            detachCount += 1
            return {
              kind: 'route',
              payload:
                detachCount === 1
                  ? { state: 'release-failed', failureCount: 1 }
                  : { state: 'released', failureCount: 0 }
            }
          }
          return { kind: 'route', payload: { state: 'ready' } }
        }),
        acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
        subscribe(listener) {
          listeners.push(listener)
          return () => listeners.splice(listeners.indexOf(listener), 1)
        }
      }
      const client = new ElectronRendererBleClient(transport)
      await expect(client.subscribeConnectionEvents('connection-admission-retry')).rejects.toMatchObject({
        normalized: { code: 'protocol.incompatible' }
      })
      expectConsoleErrorMatching(
        '[ElectronRendererBleClient] Connection lifecycle admission failed; local stream quarantined:',
        {
          handle: 'connection-events-client-1',
          error: expect.objectContaining({ normalized: expect.objectContaining({ code: 'protocol.incompatible' }) })
        }
      )
      expect(detachCount).toBe(1)
      expect(client.connectionEventSubscriptions).toHaveProperty('size', 1)

      await jest.advanceTimersByTimeAsync(100)
      expect(detachCount).toBe(2)
      expect(client.connectionEventSubscriptions).toHaveProperty('size', 0)

      const resubscribed = await client.subscribeConnectionEvents('connection-admission-retry')
      listeners[0]({
        rendererLease: bootstrapValue.rendererLease,
        eventId: 'malformed-lifecycle-event',
        streamId: resubscribed.handle,
        item: { kind: 'terminal', reason: 'source-failed' }
      })
      await flushAsyncWork()
      expectConsoleErrorMatching(
        '[ElectronRendererBleClient] Connection lifecycle event decoding failed; stream quarantined:',
        {
          streamId: resubscribed.handle,
          error: expect.objectContaining({ normalized: expect.objectContaining({ code: 'protocol.malformed' }) })
        }
      )
      expect(detachCount).toBe(3)
      expect(client.connectionEventSubscriptions).toHaveProperty('size', 0)
      await jest.advanceTimersByTimeAsync(500)
      expect(detachCount).toBe(3)

      const cleanResubscription = await client.subscribeConnectionEvents('connection-admission-retry')
      await expect(cleanResubscription.unsubscribe()).resolves.toEqual({ state: 'released', failureCount: 0 })
      expect(detachCount).toBe(4)
      await client.destroy()
    } finally {
      jest.useRealTimers()
    }
  })

  test('aborts and drains a destroyed renderer in-flight operation before releasing a late connection result', async () => {
    const connectStarted = deferred()
    const connectResult = deferred()
    const disconnect = jest.fn(async () => released())
    const connection = createConnection(
      'peer-pending',
      createDatabase({ values: createControlledStream(), remove: jest.fn() }),
      disconnect
    )
    let signal = null
    const current = createMainFixture({
      connect: jest.fn(async (_peerId, options) => {
        signal = options.signal
        connectStarted.resolve()
        return connectResult.promise
      })
    })
    const sender = createSender('client-pending', 'window-pending', 'session-pending')
    const renderer = await bootstrap(current, sender)
    const pendingRoute = current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-pending' })
    )
    await connectStarted.promise
    sender.destroy()
    await flushAsyncWork()
    expect(signal.aborted).toBe(true)
    connectResult.resolve(connection)
    await expect(pendingRoute).resolves.toMatchObject({
      kind: 'failure',
      error: { code: 'operation.aborted', operation: 'electron-main-router.connection.connect' }
    })
    await flushAsyncWork()
    expect(disconnect).toHaveBeenCalledTimes(1)
    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 2, 'connection.connect', { peerId: 'peer-pending' })
      ),
      { code: 'ownership.denied' }
    )
    await current.binding.destroy()
  })

  test('quarantines a late connect success after its Electron IPC deadline expires', async () => {
    const connectStarted = deferred()
    const connectResult = deferred()
    const disconnect = jest.fn(async () => released())
    const connection = createConnection(
      'peer-deadline',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      disconnect
    )
    const current = createMainFixture({
      connect: jest.fn(async () => {
        connectStarted.resolve()
        return connectResult.promise
      }),
      monotonicNow: jest.fn().mockReturnValueOnce(0).mockReturnValueOnce(20)
    })
    const sender = createSender('client-deadline', 'window-deadline', 'session-deadline')
    const renderer = await bootstrap(current, sender)
    const pendingRoute = current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-deadline', budgetMs: 10 })
    )
    await connectStarted.promise
    connectResult.resolve(connection)

    await expect(pendingRoute).resolves.toMatchObject({
      kind: 'failure',
      error: { code: 'operation.timed-out', operation: 'electron-main-router.connection.connect' }
    })
    expect(disconnect).toHaveBeenCalledTimes(1)
    expect(current.router.resources.get(String(renderer.rendererLease.leaseId)).connections).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('projects the real authenticated router into the common public manager journey', async () => {
    const scanStream = createControlledStream()
    const notificationStream = createControlledStream()
    const orderedStream = createControlledStream()
    let orderedClosed = false
    let orderedCloseAttempts = 0
    const recordingReceipt = {
      kind: 'started',
      receipt: {
        version: 2,
        recordingId: 'electron-recording',
        collectionId: '1',
        state: 'active',
        sourceGeneration: null,
        members: [
          {
            memberId: '0',
            acquisition: 'acquired',
            delivery: 'notification',
            cleanupReleased: false,
            cleanupError: null
          }
        ],
        setupFailure: null,
        fenceFailure: null,
        error: null,
        inspectionError: null,
        driverError: null
      }
    }
    let publicJournalAcknowledged = false
    const recordingMarkerStatus = { state: 'admitted', ordinal: '12', write: { state: 'settled', error: null } }
    const recordingMarker = {
      start: jest.fn(async () => recordingMarkerStatus),
      status: jest.fn(async () => recordingMarkerStatus),
      cancel: jest.fn(async () => recordingMarkerStatus),
      forget: jest.fn(async () => {
        if (!publicJournalAcknowledged)
          throw contractError('lifecycle.invalid-state', 'gatt', 'test.recording-marker.unacknowledged')
      })
    }
    const recordingOwner = {
      start: jest.fn(async () => recordingReceipt),
      status: jest.fn(async () => ({ state: 'result', result: recordingReceipt })),
      retire: jest.fn(async () => undefined),
      recoveryHandle: () => ({ kind: 'ordered-recording-recovery' }),
      reserveMarkerWrite: () => recordingMarker
    }
    const lifecycleStream = createConnectionLifecycleStream()
    const serviceUuid = '0000180d-0000-1000-8000-00805f9b34fb'
    const characteristicUuid = '00002a37-0000-1000-8000-00805f9b34fb'
    const descriptorUuid = '00002901-0000-1000-8000-00805f9b34fb'
    const characteristic = {
      path: { ...characteristicPath(), serviceUuid, characteristicUuid },
      properties: {
        broadcast: false,
        read: true,
        writeWithResponse: true,
        writeWithoutResponse: true,
        authenticatedSignedWrites: false,
        notify: true,
        indicate: false,
        extendedProperties: false,
        reliableWrite: false,
        writableAuxiliaries: false,
        availability: {
          broadcast: 'known',
          read: 'known',
          writeWithResponse: 'known',
          writeWithoutResponse: 'known',
          authenticatedSignedWrites: 'known',
          notify: 'known',
          indicate: 'known',
          extendedProperties: 'known',
          reliableWrite: 'known',
          writableAuxiliaries: 'known'
        }
      },
      access: { read: 'none', write: 'none' }
    }
    const descriptor = {
      path: { ...characteristic.path, descriptorUuid, descriptorOccurrence: 0 },
      properties: {
        read: true,
        write: true,
        availability: { read: 'known', write: 'known' },
        access: { read: 'none', write: 'none' }
      }
    }
    const database = {
      path: { databaseId: 'database-public', databaseGeneration: 'database-generation-public' },
      snapshot: jest.fn(async () => ({
        path: { databaseId: 'database-public', databaseGeneration: 'database-generation-public' },
        services: [{ path: { serviceUuid, serviceOccurrence: 0 }, primary: true, includedServices: [] }],
        characteristics: [
          characteristic,
          {
            ...characteristic,
            path: { ...characteristic.path, characteristicUuid: '00002a38-0000-1000-8000-00805f9b34fb' }
          }
        ],
        descriptors: [descriptor]
      })),
      reserveOrderedRecordingStart: jest.fn(() => recordingOwner),
      reserveOrderedRecordingMarker: jest.fn(() => recordingMarker),
      read: jest.fn(async () => new Uint8Array([1, 2, 3])),
      readReceipt: jest.fn(async () => ({ value: new Uint8Array([1, 2, 3]), provenance: 'read-or-notification' })),
      writeWhenReady: jest.fn(async (_path, bytes, options) => {
        expect(options.mode).toBe('without-response')
        return {
          terminal: { correlation: 'ready-write-correlation', outcome: 'succeeded', cause: null },
          commitState: 'unknown',
          bytesSubmitted: bytes.byteLength
        }
      }),
      acquireWrite: jest.fn(async () => ({
        mtuBytes: 23,
        write: jest.fn(async bytes => ({
          terminal: { correlation: 'acquired-write', outcome: 'succeeded', cause: null },
          commitState: 'unknown',
          bytesSubmitted: bytes.byteLength
        })),
        close: jest.fn(async () => released())
      })),
      acquireNotifications: jest.fn(async () => {
        const values = createControlledStream()
        return {
          mtuBytes: 23,
          values,
          close: jest.fn(async () => {
            values.close()
            return released()
          })
        }
      }),
      write: jest.fn(async (_path, bytes) => ({
        terminal: { correlation: 'write-correlation', outcome: 'succeeded', cause: null },
        commitState: 'confirmed',
        bytesSubmitted: bytes.byteLength
      })),
      readDescriptor: jest.fn(async () => new Uint8Array([4])),
      writeDescriptor: jest.fn(async (_path, bytes) => ({
        terminal: { correlation: 'descriptor-write-correlation', outcome: 'succeeded', cause: null },
        commitState: 'confirmed',
        bytesSubmitted: bytes.byteLength
      })),
      subscribeOrdered: jest.fn(async members => ({
        state: 'ready',
        members: members.map(member => ({
          ...member,
          requestedDelivery: member.deliveryMode,
          effectiveDelivery: 'notification'
        })),
        stream: {
          limits: { itemCapacity: 8, byteCapacity: 1024, reservedControlCapacity: 1 },
          [Symbol.asyncIterator]: () => orderedStream[Symbol.asyncIterator](),
          close: async () => {
            orderedCloseAttempts += 1
            if (orderedCloseAttempts === 1) return { group: failed('ordered-group'), members: [] }
            if (!orderedClosed) {
              orderedClosed = true
              orderedStream.push({ kind: 'terminal', reason: 'closed', uncertainTail: false })
              orderedStream.close()
            }
            return { group: released(), members: [] }
          }
        }
      })),
      subscribe: jest.fn(async () => ({
        subscriptionId: 'subscription-public',
        values: notificationStream,
        remove: jest.fn(async () => {
          notificationStream.push({
            kind: 'terminal',
            reason: 'owner-released',
            droppedItems: 0,
            droppedBytes: 0,
            replacedItems: 0
          })
          return released()
        })
      }))
    }
    const connection = {
      ...createConnection(
        'peer-public',
        database,
        jest.fn(async () => {
          lifecycleStream.close()
          return released()
        }),
        lifecycleStream
      ),
      readRssi: jest.fn(async () => ({ rssi: -42 })),
      ownerLeaseId: 'internal-owner-lease'
    }
    let current
    current = createMainFixture({
      capabilities: () => completeCapabilityDescriptors(),
      scan: jest.fn(async () => ({
        observations: scanStream,
        stop: jest.fn(async () => {
          scanStream.close()
          return released()
        })
      })),
      connect: jest.fn(async () => connection),
      adapterState: jest.fn(async () => ({
        availability: 'available',
        authorization: 'granted',
        power: 'on',
        backendGeneration: current.currentAttachment.backendGeneration,
        updatedAt: 1,
        safeReason: null
      }))
    })
    const sender = createSender('client-public-router', 'window-public-router', 'session-public-router')
    const listeners = []
    const originalSend = sender.send
    sender.send = (channel, event) => {
      originalSend.call(sender, channel, event)
      for (const listener of [...listeners]) listener(event)
    }
    let acquiredWriterHandle
    let cancelBeforeOpen = null
    let loseMarkerReserve = true
    let loseMarkerStart = true
    let loseRecordingReserve = true
    let loseRecordingStart = true
    let loseOrderedOpen = true
    let loseOrderedResponse = true
    const rendererTransport = {
      invoke: async request => {
        if (request.kind === 'route' && request.envelope.command === 'gatt.ordered.open' && cancelBeforeOpen !== null) {
          cancelBeforeOpen.abort()
          throw new Error('synthetic canceled before delivery')
        }
        const response = await current.port.handler({ sender }, request)
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered.marker.reserve' &&
          response.kind === 'route' &&
          loseMarkerReserve
        ) {
          loseMarkerReserve = false
          throw new Error('synthetic lost marker reservation')
        }
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered.marker.start' &&
          response.kind === 'route' &&
          loseMarkerStart
        ) {
          loseMarkerStart = false
          throw new Error('synthetic lost marker start')
        }
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered-recording.reserve' &&
          response.kind === 'route' &&
          loseRecordingReserve
        ) {
          loseRecordingReserve = false
          throw new Error('synthetic lost recording reservation')
        }
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered-recording.start' &&
          response.kind === 'route' &&
          loseRecordingStart
        ) {
          loseRecordingStart = false
          throw new Error('synthetic lost recording start')
        }
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered.open' &&
          response.kind === 'route' &&
          loseOrderedOpen
        ) {
          loseOrderedOpen = false
          throw new Error('synthetic lost open response')
        }
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered.next' &&
          response.kind === 'route' &&
          response.payload.state === 'item' &&
          loseOrderedResponse
        ) {
          loseOrderedResponse = false
          throw new Error('synthetic lost ordered response')
        }
        if (request.kind === 'route' && request.envelope.command === 'gatt.acquire-write' && response.kind === 'route')
          acquiredWriterHandle = response.payload.handle
        return response
      },
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      },
      acknowledge: (rendererLease, eventId) =>
        current.port.handler({ sender }, { kind: 'event.ack', rendererLease, eventId })
    }
    const manager = await createElectronRendererBleManager({ transport: rendererTransport })
    await expect(manager.adapter.state()).resolves.toMatchObject({ availability: 'available', power: 'on' })

    const present = (value, provenance = 'observed') => ({ state: 'present', value, provenance })
    const unavailable = reason => ({ state: 'unavailable', reason, provenance: 'not-provided' })
    const scan = await manager.scan()
    const observation = scan.observations[Symbol.asyncIterator]().next()
    scanStream.push({
      kind: 'value',
      value: {
        device: {
          id: 'peer-public',
          backendInstanceId: 'electron-backend',
          scope: 'backend',
          stableAcrossRestarts: false,
          address: { value: 'peer-public', type: 'opaque' }
        },
        provenance: 'platform-raw',
        sourceTimestamp: unavailable('platform-clock-not-provided'),
        receivedAtMonotonicMs: 1,
        ingressOrdinal: 1,
        scanSessionId: 'scan-public',
        localName: present('Public peer'),
        rssi: present(-40),
        txPower: present(-8),
        connectable: present(true),
        appearance: present(961),
        serviceUuids: present([serviceUuid]),
        solicitedServiceUuids: present(['0000180f-0000-1000-8000-00805f9b34fb']),
        overflowServiceUuids: unavailable('platform-does-not-report-overflow'),
        serviceData: present([{ serviceUuid, value: new Uint8Array([1, 2]) }]),
        manufacturerData: present([{ companyIdentifier: 76, value: new Uint8Array([3, 4]) }]),
        rawRecord: present(new Uint8Array([5, 6])),
        scanResponseRecord: unavailable('scan-response-not-observed')
      }
    })
    await expect(observation).resolves.toMatchObject({
      done: false,
      value: { kind: 'value', value: { peer: { id: 'peer-public' } } }
    })
    await expect(scan.stop()).resolves.toMatchObject({ state: 'released', failures: [] })
    await expect(scan.stop()).resolves.toEqual({ state: 'released', failures: [] })

    const publicConnection = await manager.connect('peer-public')
    await expect(publicConnection.controls.readRssi()).resolves.toMatchObject({ rssi: -42, state: 'measured' })
    const publicDatabase = await publicConnection.discover()
    const publicCharacteristic = publicDatabase.characteristic('180d', '2a37')
    const secondCharacteristic = publicDatabase.characteristic('180d', '2a38')
    const recordingStart = publicDatabase.reserveOrderedRecordingStart()
    const recordingMembers = [{ memberId: 'A', characteristic: publicCharacteristic }]
    const recordingOptions = { recording: { id: 'electron-recording', maxBytes: 1048576, maxRecords: 100 } }
    await expect(recordingStart.start(recordingMembers, recordingOptions)).rejects.toThrow(
      'synthetic lost recording reservation'
    )
    await expect(recordingStart.status()).resolves.toEqual({ state: 'unknown' })
    await expect(recordingStart.start(recordingMembers, recordingOptions)).rejects.toThrow(
      'synthetic lost recording start'
    )
    await expect(recordingStart.status()).resolves.toMatchObject({
      state: 'result',
      result: { kind: 'started', receipt: { recordingId: 'electron-recording' } }
    })
    await expect(recordingStart.start(recordingMembers, recordingOptions)).resolves.toMatchObject({ kind: 'started' })
    expect(recordingOwner.start).toHaveBeenCalledTimes(1)
    const recordingMarkerWriter = recordingStart.reserveMarkerWrite()
    await expect(
      recordingMarkerWriter.start(publicCharacteristic, new Uint8Array([21]), 'with-response')
    ).resolves.toMatchObject(recordingMarkerStatus)
    await expect(recordingMarkerWriter.forget()).rejects.toMatchObject({ code: 'lifecycle.invalid-state' })
    publicJournalAcknowledged = true
    await recordingMarkerWriter.forget()
    expect(recordingMarker.forget).toHaveBeenCalledTimes(2)
    await recordingStart.retire()
    expect(recordingOwner.retire).toHaveBeenCalledTimes(1)
    const ordered = await publicDatabase.subscribeOrdered([
      { memberId: 'A', characteristic: publicCharacteristic },
      { memberId: 'B', characteristic: secondCharacteristic }
    ])
    expect(ordered.state).toBe('ready')
    expect(database.subscribeOrdered).toHaveBeenCalledTimes(1)
    const orderedIterator = ordered.stream[Symbol.asyncIterator]()
    for (const [memberId, ordinal] of [
      ['A', '9007199254740993'],
      ['B', '18446744073709551614'],
      ['A', '18446744073709551615']
    ]) {
      orderedStream.push({
        kind: 'value',
        collectionId: 'collection',
        connectionGeneration: 'connection-generation-peer-public',
        databaseGeneration: 'database-generation-public',
        memberId,
        ordinal,
        sourceMembership: { member: memberId === 'A' ? '0' : '1', epoch: '18446744073709551615' },
        value: new Uint8Array([0, 255]),
        delivery: 'notification',
        provenance: 'notification'
      })
    }
    await expect(orderedIterator.next()).rejects.toThrow('synthetic lost ordered response')
    for (const [memberId, ordinal] of [
      ['A', '9007199254740993'],
      ['B', '18446744073709551614'],
      ['A', '18446744073709551615']
    ]) {
      await expect(orderedIterator.next()).resolves.toMatchObject({
        done: false,
        value: {
          memberId,
          ordinal,
          sourceMembership: { member: memberId === 'A' ? '0' : '1', epoch: '18446744073709551615' },
          value: new Uint8Array([0, 255])
        }
      })
    }
    await expect(ordered.stream.close()).resolves.toMatchObject({ group: { state: 'release-failed' } })
    await expect(ordered.stream.close()).resolves.toMatchObject({ group: { state: 'released' } })
    await expect(orderedIterator.next()).resolves.toMatchObject({ value: { kind: 'terminal' } })
    await expect(orderedIterator.next()).resolves.toMatchObject({ done: true })
    const publicMarkerSource = createControlledStream()
    const publicMarkerStatus = { state: 'admitted', ordinal: '1', write: { state: 'settled', error: null } }
    const publicNativeMarker = {
      start: jest.fn(async () => publicMarkerStatus),
      status: jest.fn(async () => publicMarkerStatus),
      cancel: jest.fn(async () => publicMarkerStatus),
      forget: jest.fn(async () => undefined)
    }
    const markerCleanup = { group: released(), members: [] }
    database.subscribeOrdered.mockImplementationOnce(async members => ({
      state: 'ready',
      members: members.map(member => ({
        ...member,
        requestedDelivery: member.deliveryMode,
        effectiveDelivery: 'notification'
      })),
      stream: {
        limits: { itemCapacity: 8, byteCapacity: 1024, reservedControlCapacity: 1 },
        reserveMarkerWrite: () => publicNativeMarker,
        [Symbol.asyncIterator]: () => publicMarkerSource[Symbol.asyncIterator](),
        close: async () => markerCleanup,
        discard: async () => {
          publicMarkerSource.close()
          return markerCleanup
        }
      }
    }))
    const markedSetup = await publicDatabase.subscribeOrdered([{ memberId: 'A', characteristic: publicCharacteristic }])
    const markerWriter = markedSetup.stream.reserveMarkerWrite()
    await expect(markerWriter.start(publicCharacteristic, new Uint8Array([12, 13]), 'with-response')).rejects.toThrow(
      'synthetic lost marker reservation'
    )
    await expect(markerWriter.status()).resolves.toMatchObject({ state: 'idle' })
    await expect(markerWriter.start(publicCharacteristic, new Uint8Array([12, 13]), 'with-response')).rejects.toThrow(
      'synthetic lost marker start'
    )
    await expect(markerWriter.status()).resolves.toMatchObject(publicMarkerStatus)
    await expect(
      markerWriter.start(publicCharacteristic, new Uint8Array([12, 13]), 'with-response')
    ).resolves.toMatchObject(publicMarkerStatus)
    expect(publicNativeMarker.start).toHaveBeenCalledTimes(1)
    expect(publicNativeMarker.start.mock.calls[0][1]).toEqual(new Uint8Array([12, 13]))
    await expect(markerWriter.forget()).rejects.toMatchObject({ code: 'lifecycle.invalid-state' })
    const markerIterator = markedSetup.stream[Symbol.asyncIterator]()
    publicMarkerSource.push({
      kind: 'marker',
      collectionId: 'marker-c',
      connectionGeneration: 'connection-generation-peer-public',
      databaseGeneration: 'database-generation-public',
      markerId: '77',
      ordinal: '1'
    })
    publicMarkerSource.push({ kind: 'terminal', reason: 'closed', uncertainTail: false })
    publicMarkerSource.close()
    await expect(markerIterator.next()).resolves.toMatchObject({
      value: { kind: 'marker', markerId: '77', ordinal: '1' }
    })
    await expect(markerIterator.next()).resolves.toMatchObject({ value: { kind: 'terminal' } })
    await markerWriter.forget()
    await markedSetup.stream.close()
    await expect(markerIterator.next()).resolves.toMatchObject({ done: true })
    expect(publicNativeMarker.forget).toHaveBeenCalledTimes(1)
    const lateOrdered = createControlledStream()
    const setupClose = jest
      .fn()
      .mockResolvedValueOnce({ group: failed('setup-group'), members: [] })
      .mockImplementationOnce(async () => {
        lateOrdered.push({ kind: 'terminal', reason: 'operation-aborted', uncertainTail: true })
        lateOrdered.close()
        return { group: released(), members: [] }
      })
    database.subscribeOrdered.mockResolvedValueOnce({
      state: 'failed',
      error: {
        code: 'operation.aborted',
        domain: 'gatt',
        operation: 'test.setup',
        platform: null,
        retryability: 'caller-decides'
      },
      members: [
        { memberId: 'A', acquisition: 'acquired' },
        { memberId: 'B', acquisition: 'indeterminate' }
      ],
      observations: [
        {
          kind: 'value',
          collectionId: 'collection-failed',
          connectionGeneration: 'connection-generation-peer-public',
          databaseGeneration: 'database-generation-public',
          memberId: 'A',
          ordinal: '18446744073709551614',
          value: new Uint8Array([255]),
          delivery: 'notification',
          provenance: 'notification'
        }
      ],
      uncertainTail: true,
      cleanup: { group: failed('setup-group'), members: [] },
      stream: {
        limits: { itemCapacity: 8, byteCapacity: 1024, reservedControlCapacity: 1 },
        [Symbol.asyncIterator]: () => lateOrdered[Symbol.asyncIterator](),
        close: setupClose
      },
      close: setupClose
    })
    const failedOrdered = await publicDatabase.subscribeOrdered([
      { memberId: 'A', characteristic: publicCharacteristic },
      { memberId: 'B', characteristic: secondCharacteristic }
    ])
    expect(failedOrdered).toMatchObject({
      state: 'failed',
      error: { code: 'operation.aborted' },
      members: [{ acquisition: 'acquired' }, { acquisition: 'indeterminate' }],
      observations: [{ ordinal: '18446744073709551614', value: new Uint8Array([255]) }],
      uncertainTail: true
    })
    const lateIterator = failedOrdered.stream[Symbol.asyncIterator]()
    lateOrdered.push({
      kind: 'value',
      collectionId: 'collection-failed',
      connectionGeneration: 'connection-generation-peer-public',
      databaseGeneration: 'database-generation-public',
      memberId: 'A',
      ordinal: '18446744073709551615',
      value: new Uint8Array([254]),
      delivery: 'notification',
      provenance: 'notification'
    })
    await expect(lateIterator.next()).resolves.toMatchObject({ value: { value: new Uint8Array([254]) } })
    await expect(failedOrdered.close()).resolves.toMatchObject({ group: { state: 'release-failed' } })
    await expect(failedOrdered.close()).resolves.toMatchObject({ group: { state: 'released' } })
    await expect(failedOrdered.close()).resolves.toMatchObject({ group: { state: 'released' } })
    await expect(lateIterator.next()).resolves.toMatchObject({ value: { kind: 'terminal' } })
    await expect(lateIterator.next()).resolves.toMatchObject({ done: true })
    expect(setupClose).toHaveBeenCalledTimes(2)
    cancelBeforeOpen = new AbortController()
    await expect(
      publicDatabase.subscribeOrdered([{ memberId: 'A', characteristic: publicCharacteristic }], {
        signal: cancelBeforeOpen.signal
      })
    ).rejects.toThrow('synthetic canceled before delivery')
    expect(database.subscribeOrdered).toHaveBeenCalledTimes(3)
    cancelBeforeOpen = null
    await expect(publicCharacteristic.read()).resolves.toEqual(new Uint8Array([1, 2, 3]))
    // The main process forwards the radio's provenance verbatim to the renderer.
    await expect(publicCharacteristic.readReceipt()).resolves.toEqual({
      value: new Uint8Array([1, 2, 3]),
      provenance: 'read-or-notification'
    })
    await expect(publicCharacteristic.write(new Uint8Array([7]))).resolves.toMatchObject({
      terminal: { outcome: 'succeeded' },
      commitState: 'confirmed'
    })
    const waitingBytes = new Uint8Array([42])
    const waitingWrite = publicCharacteristic.writeWhenReady(waitingBytes)
    waitingBytes[0] = 99
    await expect(waitingWrite).resolves.toMatchObject({ commitState: 'unknown' })
    expect(database.writeWhenReady).toHaveBeenCalledTimes(1)
    expect(database.writeWhenReady.mock.calls[0][1]).toEqual(new Uint8Array([42]))
    const acquiredWriter = await publicCharacteristic.acquireWrite()
    expect(acquiredWriter.mtuBytes).toBe(23)
    const acquiredBytes = new Uint8Array([42])
    const acquiredWrite = acquiredWriter.write(acquiredBytes)
    acquiredBytes[0] = 99
    await expect(acquiredWrite).resolves.toMatchObject({ commitState: 'unknown' })
    const nativeWriter = await database.acquireWrite.mock.results[0].value
    expect(nativeWriter.write.mock.calls[0][0]).toEqual(new Uint8Array([42]))
    const foreignSender = createSender('client-acquired-foreign', 'window-acquired-foreign', 'session-acquired-foreign')
    const foreignRenderer = await bootstrap(current, foreignSender)
    await expectIpcFailure(
      current.port.handler(
        { sender: foreignSender },
        commandRequest(current, foreignRenderer, 1, 'gatt.acquired-write.close', {
          acquiredHandle: acquiredWriterHandle
        })
      ),
      { code: 'ownership.denied' }
    )
    nativeWriter.close.mockResolvedValueOnce(failed('acquired-write'))
    await expect(acquiredWriter.close()).resolves.toMatchObject({ state: 'release-failed' })
    await expect(acquiredWriter.close()).resolves.toMatchObject({ state: 'released' })
    await expect(acquiredWriter.close()).resolves.toMatchObject({ state: 'released' })
    expect(nativeWriter.close).toHaveBeenCalledTimes(2)
    const acquiredNotifications = await publicCharacteristic.acquireNotifications()
    expect(acquiredNotifications.mtuBytes).toBe(23)
    const acquiredIterator = acquiredNotifications.values[Symbol.asyncIterator]()
    const acquiredValue = acquiredIterator.next()
    const nativeNotifications = await database.acquireNotifications.mock.results[0].value
    nativeNotifications.values.push({ kind: 'value', value: { value: new Uint8Array([8]), delivery: 'notification' } })
    await expect(acquiredValue).resolves.toMatchObject({
      value: { kind: 'value', value: { value: new Uint8Array([8]) } }
    })
    await acquiredIterator.return()
    await expect(acquiredNotifications.close()).resolves.toMatchObject({ state: 'released' })
    await expect(acquiredNotifications.close()).resolves.toMatchObject({ state: 'released' })
    expect(nativeNotifications.close).toHaveBeenCalledTimes(1)
    const publicDescriptor = publicCharacteristic.descriptor('2901')
    await expect(publicDescriptor.read()).resolves.toEqual(new Uint8Array([4]))
    const subscription = await publicCharacteristic.subscribe()
    const notification = subscription.values[Symbol.asyncIterator]().next()
    notificationStream.push({ kind: 'value', value: { value: new Uint8Array([9]), delivery: 'notification' } })
    await expect(notification).resolves.toMatchObject({
      done: false,
      value: { kind: 'value', value: { value: new Uint8Array([9]), delivery: 'notification' } }
    })
    await expect(subscription.remove()).resolves.toMatchObject({ state: 'released', failures: [] })
    await expect(subscription.remove()).resolves.toEqual({ state: 'released', failures: [] })
    const disconnectSubscription = await publicCharacteristic.subscribe()
    const pendingNotification = disconnectSubscription.values[Symbol.asyncIterator]().next()
    const writerAtDisconnect = await publicCharacteristic.acquireWrite()
    const notificationsAtDisconnect = await publicCharacteristic.acquireNotifications()
    const nativeWriterAtDisconnect = await database.acquireWrite.mock.results[1].value
    const nativeNotificationsAtDisconnect = await database.acquireNotifications.mock.results[1].value
    await expect(publicConnection.release()).resolves.toMatchObject({ state: 'released', failures: [] })
    await expect(publicConnection.release()).resolves.toEqual({ state: 'released', failures: [] })
    await expect(pendingNotification).resolves.toMatchObject({ done: false, value: { kind: 'terminal' } })
    await expect(disconnectSubscription.remove()).resolves.toEqual({ state: 'released', failures: [] })
    await expect(writerAtDisconnect.close()).resolves.toMatchObject({ state: 'released' })
    await expect(notificationsAtDisconnect.close()).resolves.toMatchObject({ state: 'released' })
    expect(nativeWriterAtDisconnect.close).toHaveBeenCalledTimes(1)
    expect(nativeNotificationsAtDisconnect.close).toHaveBeenCalledTimes(1)
    await expect(manager.destroy()).resolves.toMatchObject({ state: 'released', failures: [] })
  })

  test('Electron marker reservation retains credit until its source marker is acknowledged', async () => {
    const { OrderedDelivery } = require('../src/ipc/ordered-delivery')
    const current = createMainFixture()
    const sender = createSender('marker-client', 'marker-window', 'marker-session')
    const renderer = await bootstrap(current, sender)
    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    const source = createControlledStream()
    const markerStatus = { state: 'admitted', ordinal: '42', write: { state: 'settled', error: null } }
    const marker = {
      start: jest.fn(async () => markerStatus),
      status: jest.fn(async () => markerStatus),
      cancel: jest.fn(async () => markerStatus),
      forget: jest.fn(async () => undefined)
    }
    const stream = {
      reserveMarkerWrite: () => marker,
      discard: async () => {
        source.close()
        return {
          group: released(),
          members: [],
          discarded: { values: '0', bytes: '0', controls: '0', uncertainTail: true, terminal: null, losses: [] }
        }
      },
      close: async () => ({ group: released(), members: [] })
    }
    resources.connections.set('connection', { peerId: 'peer', disconnect: jest.fn(async () => released()) })
    resources.databases.set('db', {
      connectionHandle: 'connection',
      database: {},
      characteristics: new Map([['ch', characteristicPath()]]),
      descriptors: new Map()
    })
    const markerKey = JSON.stringify([resources.ownerKey, String(resources.rendererLease.leaseId), 'group'])
    resources.orderedGroups.set('group', {
      databaseHandle: 'db',
      markerKey,
      acknowledgedMarkerOrdinals: new Set(),
      setup: { state: 'ready', stream },
      delivery: new OrderedDelivery(source[Symbol.asyncIterator]()),
      pendingSetupObservations: [],
      cleanupReleased: false,
      cleanupResponse: null
    })
    const reserve = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'gatt.ordered.marker.reserve', {
        orderedHandle: 'group',
        reservationToken: 'token'
      })
    )
    const markerHandle = reserve.payload.markerHandle
    const replay = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.ordered.marker.reserve', {
        orderedHandle: 'group',
        reservationToken: 'token'
      })
    )
    expect(replay.payload.markerHandle).toBe(markerHandle)
    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'gatt.ordered.marker.reserve', {
          orderedHandle: 'group',
          reservationToken: 'other'
        })
      ),
      { code: 'stream.quota' }
    )
    const started = await current.port.handler(
      { sender },
      commandRequest(
        current,
        renderer,
        4,
        'gatt.ordered.marker.start',
        { orderedHandle: 'group', markerHandle, databaseHandle: 'db', characteristicHandle: 'ch', withResponse: true },
        new Uint8Array([4, 5])
      )
    )
    expect(started.payload).toMatchObject({ statusFormat: 'public', status: markerStatus })
    expect(marker.start).toHaveBeenCalledTimes(1)
    expect(marker.start.mock.calls[0][1]).toEqual(new Uint8Array([4, 5]))
    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 5, 'gatt.ordered.marker.forget', { orderedHandle: 'group', markerHandle })
      ),
      { code: 'lifecycle.invalid-state' }
    )
    source.push({
      kind: 'marker',
      collectionId: 'group',
      connectionGeneration: 'generation',
      databaseGeneration: 'db-generation',
      markerId: '77',
      ordinal: '42'
    })
    expect(
      (
        await current.port.handler(
          { sender },
          commandRequest(current, renderer, 6, 'gatt.ordered.next', { orderedHandle: 'group' })
        )
      ).payload.state
    ).toBe('empty')
    await new Promise(resolve => setImmediate(resolve))
    const item = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 7, 'gatt.ordered.next', { orderedHandle: 'group' })
    )
    expect(item.payload).toMatchObject({ state: 'item', item: { kind: 'marker', ordinal: '42' } })
    await current.port.handler(
      { sender },
      commandRequest(current, renderer, 8, 'gatt.ordered.next', {
        orderedHandle: 'group',
        ackDeliveryId: item.payload.deliveryId
      })
    )
    expect(
      (
        await current.port.handler(
          { sender },
          commandRequest(current, renderer, 9, 'gatt.ordered.marker.forget', { orderedHandle: 'group', markerHandle })
        )
      ).payload
    ).toEqual({ forgotten: true })
    expect(
      (
        await current.port.handler(
          { sender },
          commandRequest(current, renderer, 10, 'gatt.ordered.marker.forget', { orderedHandle: 'group', markerHandle })
        )
      ).payload
    ).toEqual({ forgotten: true })
    expect(marker.forget).toHaveBeenCalledTimes(1)
    await current.binding.destroy()
  })

  test('replacement renderer discovers and retires a process-owned recording start', async () => {
    const { DesktopRustCoreBackend } = require('../src/backends/desktop/desktop-rust-core-provider')
    const backend = Object.create(DesktopRustCoreBackend.prototype)
    backend.orderedFinishedObservers = new Set()
    backend.orderedRecorderSessions = new Map()
    backend.assertAlive = () => undefined
    backend.recoverTerminalEvidenceForRecipientWithStatus = jest.fn(async () => ({ records: [], busyProducers: [] }))
    let stopState = {
      recording: { version: 2, state: 'waiting-drain', error: null },
      hostCleanup: { state: 'pending' }
    }
    const envelope = value => JSON.stringify({ ok: true, value })
    backend.central = {
      orderedRecordingReceiptVersion: () => 2,
      continuationConfigureRecordingDirectory: async () => envelope({ state: 'configured', encrypted: false }),
      continuationRecordingStore: () => ({ stopOrdered: async () => envelope(stopState) })
    }
    const current = createMainFixture({}, backend)
    const sender = createSender('record-client', 'record-window', 'old-session')
    const renderer = await bootstrap(current, sender)
    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    const receipt = {
      kind: 'started',
      receipt: {
        version: 1,
        recordingId: 'recovery-recording',
        collectionId: '2',
        state: 'active',
        sourceGeneration: null,
        members: [
          {
            memberId: '0',
            acquisition: 'acquired',
            delivery: 'notification',
            cleanupReleased: false,
            cleanupError: null
          }
        ],
        setupFailure: null,
        fenceFailure: null,
        error: null,
        inspectionError: null,
        driverError: null
      }
    }
    let journalAcknowledged = false
    const markerStatus = { state: 'admitted', ordinal: '11', write: { state: 'settled', error: null } }
    const recordingMarker = {
      start: jest.fn(async () => markerStatus),
      status: jest.fn(async () => markerStatus),
      cancel: jest.fn(async () => markerStatus),
      forget: jest.fn(async () => {
        if (!journalAcknowledged)
          throw contractError('lifecycle.invalid-state', 'gatt', 'test.recording-marker.unacknowledged')
      })
    }
    const handle = {
      start: jest.fn(async () => receipt),
      status: jest.fn(async () => ({ state: 'result', result: receipt })),
      retire: jest.fn(async () => undefined),
      reserveMarkerWrite: () => recordingMarker
    }
    const connection = { peerId: 'peer', disconnect: jest.fn(async () => released()) }
    resources.connections.set('connection', connection)
    resources.databases.set('db', {
      connectionHandle: 'connection',
      database: { reserveOrderedRecordingStart: () => handle, reserveOrderedRecordingMarker: () => recordingMarker },
      characteristics: new Map([['ch', characteristicPath()]]),
      descriptors: new Map()
    })
    const reserved = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'gatt.ordered-recording.reserve', { reservationToken: 'client-token' })
    )
    const startHandle = reserved.payload.startHandle
    const started = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.ordered-recording.start', {
        startHandle,
        databaseHandle: 'db',
        members: [{ memberId: 'A', characteristicHandle: 'ch', deliveryMode: 'prefer-notification' }],
        recording: { id: 'recovery-recording', maxBytes: 1048576, maxRecords: 100 },
        streamItemCapacity: 8,
        streamByteCapacity: 1024,
        streamReservedControlCapacity: 1
      })
    )
    expect(started.payload).toMatchObject({ kind: 'started' })
    const markerReserve = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.ordered-recording.marker.reserve', {
        startHandle,
        reservationToken: 'rec-marker'
      })
    )
    const markerHandle = markerReserve.payload.markerHandle
    const marked = await current.port.handler(
      { sender },
      commandRequest(
        current,
        renderer,
        4,
        'gatt.ordered-recording.marker.start',
        { startHandle, markerHandle, databaseHandle: 'db', characteristicHandle: 'ch', withResponse: true },
        new Uint8Array([8])
      )
    )
    expect(marked.payload).toMatchObject({ statusFormat: 'public', status: markerStatus })
    await expectIpcFailure(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 5, 'gatt.ordered-recording.marker.forget', { startHandle, markerHandle })
      ),
      { code: 'lifecycle.invalid-state' }
    )
    journalAcknowledged = true
    expect(
      (
        await current.port.handler(
          { sender },
          commandRequest(current, renderer, 6, 'gatt.ordered-recording.marker.forget', { startHandle, markerHandle })
        )
      ).payload
    ).toEqual({ forgotten: true })
    journalAcknowledged = false
    const secondReserve = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 7, 'gatt.ordered-recording.marker.reserve', {
        startHandle,
        reservationToken: 'rec-marker-recovery'
      })
    )
    const secondMarkerHandle = secondReserve.payload.markerHandle
    await current.port.handler(
      { sender },
      commandRequest(
        current,
        renderer,
        8,
        'gatt.ordered-recording.marker.start',
        {
          startHandle,
          markerHandle: secondMarkerHandle,
          databaseHandle: 'db',
          characteristicHandle: 'ch',
          withResponse: true
        },
        new Uint8Array([9])
      )
    )
    sender.startNavigation()
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await awaitRendererRetirement(current.binding)
    expect(connection.disconnect).toHaveBeenCalledTimes(1)
    const replacement = createSender('record-client', 'record-window', 'old-session')
    const rebound = await bootstrap(current, replacement)
    const recovered = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 1, 'gatt.ordered-recording.starts', { limit: 1 })
    )
    expect(recovered.payload).toMatchObject({
      starts: [{ startHandle, recordingId: 'recovery-recording', state: 'result' }],
      truncated: false
    })
    const replacementResources = current.router.resources.get(String(rebound.rendererLease.leaseId))
    replacementResources.connections.set('replacement-connection', {
      peerId: 'peer',
      disconnect: jest.fn(async () => released())
    })
    replacementResources.databases.set('replacement-db', {
      connectionHandle: 'replacement-connection',
      database: { reserveOrderedRecordingMarker: () => recordingMarker },
      characteristics: new Map(),
      descriptors: new Map()
    })
    await expectIpcFailure(
      current.port.handler(
        { sender: replacement },
        commandRequest(current, rebound, 10, 'gatt.ordered-recording.marker-owner', {
          recordingId: 'recovery-recording',
          databaseHandle: 'replacement-db'
        })
      ),
      { code: 'protocol.malformed' }
    )
    const pendingMarkers = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 11, 'gatt.ordered-recording.markers', { startHandle })
    )
    expect(pendingMarkers.payload).toMatchObject({
      markers: [{ markerHandle: secondMarkerHandle, status: markerStatus }]
    })
    await expectIpcFailure(
      current.port.handler(
        { sender: replacement },
        commandRequest(current, rebound, 12, 'gatt.ordered-recording.marker.forget', {
          startHandle,
          markerHandle: secondMarkerHandle
        })
      ),
      { code: 'lifecycle.invalid-state' }
    )
    journalAcknowledged = true
    expect(
      (
        await current.port.handler(
          { sender: replacement },
          commandRequest(current, rebound, 13, 'gatt.ordered-recording.marker.forget', {
            startHandle,
            markerHandle: secondMarkerHandle
          })
        )
      ).payload
    ).toEqual({ forgotten: true })
    const status = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 2, 'gatt.ordered-recording.status', { startHandle })
    )
    expect(status.payload).toMatchObject({ state: 'result', result: { kind: 'started' } })
    const foreign = createSender('record-client', 'different-window', 'foreign-session')
    const other = await bootstrap(current, foreign)
    await expectIpcFailure(
      current.port.handler(
        { sender: foreign },
        commandRequest(current, other, 1, 'gatt.ordered-recording.status', { startHandle })
      ),
      { code: 'ownership.denied' }
    )
    const retired = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 3, 'gatt.ordered-recording.retire', { startHandle })
    )
    expect(retired.payload).toEqual({ retired: true })
    const stillOwned = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 4, 'gatt.ordered-recording.starts', {})
    )
    expect(stillOwned.payload).toMatchObject({ starts: [{ startHandle, state: 'retired' }] })
    const recordings = await backend.nativeContinuationController().recordings('/private/app/recordings')
    await recordings.stopOrdered('recovery-recording')
    expect(
      (
        await current.port.handler(
          { sender: replacement },
          commandRequest(current, rebound, 5, 'gatt.ordered-recording.starts', {})
        )
      ).payload.starts
    ).toHaveLength(1)
    stopState = {
      recording: { version: 2, state: 'finished', error: null },
      hostCleanup: {
        state: 'release-failed',
        failures: [
          {
            resourceKind: 'lease',
            error: {
              code: 'platform.failure',
              domain: 'cleanup',
              operation: 'test.stop',
              retryability: 'caller-decides',
              platform: null
            }
          }
        ]
      }
    }
    await recordings.stopOrdered('recovery-recording')
    expect(
      (
        await current.port.handler(
          { sender: replacement },
          commandRequest(current, rebound, 6, 'gatt.ordered-recording.starts', {})
        )
      ).payload.starts
    ).toHaveLength(1)
    stopState = {
      recording: { version: 2, state: 'finished', error: null },
      hostCleanup: { state: 'released', failures: [] }
    }
    await recordings.stopOrdered('recovery-recording')
    const finished = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 7, 'gatt.ordered-recording.starts', {})
    )
    expect(finished.payload.starts).toEqual([])
    await current.binding.destroy()
  })

  test('replacement renderer can inspect and acknowledge only its own abandoned group receipt', async () => {
    const { OrderedDelivery } = require('../src/ipc/ordered-delivery')
    const current = createMainFixture()
    const sender = createSender('orphan-client', 'orphan-window', 'session-old')
    const renderer = await bootstrap(current, sender)
    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    const stream = (async function* () {
      yield { kind: 'value', memberId: 'A', value: new Uint8Array([77]) }
    })()
    const delivery = new OrderedDelivery(stream)
    delivery.poll()
    await new Promise(resolve => setImmediate(resolve))
    resources.orderedGroups.set('orphan-group', {
      databaseHandle: 'db',
      setup: {
        state: 'ready',
        stream: {
          discard: async () => ({
            group: released(),
            members: [],
            discarded: {
              values: '0',
              bytes: '0',
              controls: '1',
              uncertainTail: false,
              terminal: { kind: 'terminal', reason: 'closed', uncertainTail: false },
              losses: []
            }
          })
        }
      },
      delivery
    })
    sender.startNavigation()
    sender.commitNavigation({ processId: 11, routingId: 21 })
    await awaitRendererRetirement(current.binding)
    const replacement = createSender('orphan-client', 'orphan-window', 'session-old')
    const rebound = await bootstrap(current, replacement)
    const response = await current.port.handler(
      { sender: replacement },
      commandRequest(current, rebound, 1, 'gatt.ordered.orphans', {})
    )
    expect(response.payload.receipts).toHaveLength(1)
    expect(response.payload.receipts[0]).toMatchObject({ values: '1', bytes: '1', controls: '1', uncertainTail: true })
    expect(JSON.stringify(response.payload.receipts)).not.toContain('77')
    const missingWindow = createSender('orphan-client', '', 'session-missing')
    await expectIpcFailure(
      current.port.handler({ sender: missingWindow }, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER }),
      { code: 'ownership.denied' }
    )
    const foreign = createSender('orphan-client', 'other-window', 'session-other')
    const other = await bootstrap(current, foreign)
    const foreignList = await current.port.handler(
      { sender: foreign },
      commandRequest(current, other, 1, 'gatt.ordered.orphans', {})
    )
    expect(foreignList.payload.receipts).toEqual([])
    await expectIpcFailure(
      current.port.handler(
        { sender: foreign },
        commandRequest(current, other, 2, 'gatt.ordered.orphan-ack', {
          receiptId: response.payload.receipts[0].receiptId
        })
      ),
      { code: 'ownership.denied' }
    )
    const { createDesktopOrderedDiagnostics } = require('../src/ipc/ordered-diagnostics')
    let correlation = 2
    const diagnostics = createDesktopOrderedDiagnostics({
      request: async request => {
        const result = await current.port.handler(
          { sender: replacement },
          commandRequest(current, rebound, correlation++, request.command, request.payload)
        )
        return { payload: result.payload }
      }
    })
    const inspected = await diagnostics.inspect()
    expect(inspected).toMatchObject({ truncated: false, receipts: [{ values: '1', bytes: '1' }] })
    await expect(diagnostics.acknowledge(response.payload.receipts[0].receiptId)).rejects.toThrow()
    expect(await diagnostics.read(response.payload.receipts[0].receiptId)).toMatchObject({
      terminal: { kind: 'terminal' }
    })
    await diagnostics.acknowledge(response.payload.receipts[0].receiptId)
    await diagnostics.acknowledge(response.payload.receipts[0].receiptId)
    expect((await diagnostics.inspect()).receipts).toEqual([])
    await current.binding.destroy()
  })

  test('retains a failed lifecycle iterator detach for an explicit unsubscribe retry', async () => {
    const lifecycleStream = createConnectionLifecycleStream()
    const iterator = lifecycleStream[Symbol.asyncIterator]()
    const returnIterator = iterator.return.bind(iterator)
    iterator.return = jest
      .fn()
      .mockRejectedValueOnce(new Error('first lifecycle iterator detach failed'))
      .mockImplementationOnce(returnIterator)
    const lifecycleSource = {
      [Symbol.asyncIterator]: () => iterator
    }
    const connection = createConnection(
      'peer-lifecycle-retry',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      lifecycleSource
    )
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-lifecycle-retry', 'window-lifecycle-retry', 'session-lifecycle-retry')
    const renderer = await bootstrap(current, sender)
    const connected = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-retry' })
    )
    const subscribed = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.events.subscribe', {
        connectionHandle: connected.payload.handle,
        connectionEventsHandle: 'connection-events-retry-1',
        deadline: null
      })
    )

    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 3, 'connection.events.unsubscribe', {
          connectionEventsHandle: subscribed.payload.handle
        })
      )
    ).resolves.toMatchObject({
      kind: 'route',
      payload: { state: 'release-failed', failures: [{ resourceKind: 'connection-events' }] }
    })
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .connectionEventSubscriptions.has(subscribed.payload.handle)
    ).toBe(true)
    expectConsoleErrorMatching('[ElectronConnectionEventStreamRegistry] Lifecycle iterator return failed:', {
      error: expect.objectContaining({ message: 'first lifecycle iterator detach failed' })
    })

    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 4, 'connection.events.unsubscribe', {
          connectionEventsHandle: subscribed.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'released', failures: [] } })
    expect(iterator.return).toHaveBeenCalledTimes(2)
    await current.binding.destroy()
  })

  test('retries a failed natural lifecycle terminal detach without publishing a second terminal', async () => {
    jest.useFakeTimers()
    try {
      const lifecycleStream = createConnectionLifecycleStream()
      const iterator = lifecycleStream[Symbol.asyncIterator]()
      const returnIterator = iterator.return.bind(iterator)
      iterator.return = jest
        .fn()
        .mockRejectedValueOnce(new Error('natural terminal detach failed once'))
        .mockImplementationOnce(returnIterator)
      const lifecycleSource = { [Symbol.asyncIterator]: () => iterator }
      const connection = createConnection(
        'peer-lifecycle-natural-retry',
        createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
        jest.fn(async () => released()),
        lifecycleSource
      )
      const current = createMainFixture({ connect: jest.fn(async () => connection) })
      const sender = createSender(
        'client-lifecycle-natural-retry',
        'window-lifecycle-natural-retry',
        'session-lifecycle-natural-retry'
      )
      const renderer = await bootstrap(current, sender)
      const connected = await current.port.handler(
        { sender },
        commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-natural-retry' })
      )
      const subscribed = await current.port.handler(
        { sender },
        commandRequest(current, renderer, 2, 'connection.events.subscribe', {
          connectionHandle: connected.payload.handle,
          connectionEventsHandle: 'connection-events-natural-retry-1',
          deadline: null
        })
      )
      await readyConnectionEvents(current, sender, renderer, 3, subscribed.payload.handle)
      lifecycleStream.push({
        kind: 'terminal',
        reason: 'closed',
        droppedItems: 0,
        droppedBytes: 0,
        replacedItems: 0
      })
      await flushAsyncWork()
      expect(iterator.return).toHaveBeenCalledTimes(1)
      expectConsoleErrorMatching('[ElectronConnectionEventStreamRegistry] Lifecycle iterator return failed:', {
        error: expect.objectContaining({ message: 'natural terminal detach failed once' })
      })
      expectConsoleErrorMatching('[ElectronConnectionEventStreamRegistry] Lifecycle terminal detach failed:', {
        handle: subscribed.payload.handle,
        cleanup: expect.objectContaining({ state: 'release-failed' })
      })
      expect(
        current.router.resources
          .get(String(renderer.rendererLease.leaseId))
          .connectionEventSubscriptions.has(subscribed.payload.handle)
      ).toBe(true)

      await jest.advanceTimersByTimeAsync(100)
      expect(iterator.return).toHaveBeenCalledTimes(2)
      expect(
        current.router.resources
          .get(String(renderer.rendererLease.leaseId))
          .connectionEventSubscriptions.has(subscribed.payload.handle)
      ).toBe(false)
      expect(
        sender.sent.filter(
          ({ event }) => event.streamId === subscribed.payload.handle && event.item.kind === 'terminal'
        )
      ).toHaveLength(1)
      await current.binding.destroy()
    } finally {
      jest.useRealTimers()
    }
  })

  test('defers renderer teardown connection disconnect until a failed lifecycle detach succeeds on retry', async () => {
    jest.useFakeTimers()
    try {
      const order = []
      const lifecycleStream = createConnectionLifecycleStream()
      const iterator = lifecycleStream[Symbol.asyncIterator]()
      const returnIterator = iterator.return.bind(iterator)
      iterator.return = jest
        .fn()
        .mockImplementationOnce(async () => {
          order.push('detach-failed')
          throw new Error('renderer teardown lifecycle detach failed once')
        })
        .mockImplementationOnce(async () => {
          order.push('detach-succeeded')
          return returnIterator()
        })
      const disconnect = jest.fn(async () => {
        order.push('disconnect')
        return released()
      })
      const connection = createConnection(
        'peer-lifecycle-teardown-retry',
        createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
        disconnect,
        { [Symbol.asyncIterator]: () => iterator }
      )
      const current = createMainFixture({ connect: jest.fn(async () => connection) })
      const sender = createSender(
        'client-lifecycle-teardown-retry',
        'window-lifecycle-teardown-retry',
        'session-lifecycle-teardown-retry'
      )
      const renderer = await bootstrap(current, sender)
      const connected = await current.port.handler(
        { sender },
        commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-lifecycle-teardown-retry' })
      )
      const subscribed = await current.port.handler(
        { sender },
        commandRequest(current, renderer, 2, 'connection.events.subscribe', {
          connectionHandle: connected.payload.handle,
          connectionEventsHandle: 'connection-events-teardown-retry-1',
          deadline: null
        })
      )
      await readyConnectionEvents(current, sender, renderer, 3, subscribed.payload.handle)

      sender.destroy()
      await flushAsyncWork()
      await jest.advanceTimersByTimeAsync(0)
      expect(order).toEqual(['detach-failed'])
      expect(disconnect).not.toHaveBeenCalled()
      expectConsoleErrorMatching('[ElectronConnectionEventStreamRegistry] Lifecycle iterator return failed:', {
        error: expect.objectContaining({ message: 'renderer teardown lifecycle detach failed once' })
      })
      expectConsoleErrorMatching('[ElectronMainBleBinding] Renderer lifetime cleanup reported failures:', {
        rendererLeaseId: String(renderer.rendererLease.leaseId),
        cleanup: expect.objectContaining({ state: 'release-failed' })
      })

      await jest.advanceTimersByTimeAsync(100)
      expect(order).toEqual(['detach-failed', 'detach-succeeded', 'disconnect'])
      expect(disconnect).toHaveBeenCalledTimes(1)
      await current.binding.destroy()
    } finally {
      jest.useRealTimers()
    }
  })

  test('terminalizes failed sources and oversize subscription values exactly once after native cleanup', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest.fn(async () => {
      scanStream.close()
      return released()
    })
    const subscriptionStream = createControlledStream()
    const subscriptionRemove = jest.fn(async () => {
      subscriptionStream.close()
      return released()
    })
    const subscription = { values: subscriptionStream, remove: subscriptionRemove }
    const connection = createConnection('peer-overflow', createDatabase(subscription))
    const current = createMainFixture({
      connect: jest.fn(async () => connection),
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-streams', 'window-streams', 'session-streams')
    const renderer = await bootstrap(current, sender)
    const scanResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )
    const nativeScanFailure = new Error('native scan source failed')
    scanStream.fail(nativeScanFailure)
    await flushAsyncWork()
    expectConsoleError('[ElectronRendererStreamRegistry] Stream forwarding failed:', {
      streamId: 'scan-1',
      error: nativeScanFailure
    })
    expect(scanStop).toHaveBeenCalledTimes(1)
    expect(
      current.router.resources.get(String(renderer.rendererLease.leaseId)).scans.has(scanResponse.payload.handle)
    ).toBe(false)

    const connectionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'connection.connect', { peerId: 'peer-overflow' })
    )
    const databaseResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.discover', { connectionHandle: connectionResponse.payload.handle })
    )
    const subscriptionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 4, 'gatt.subscribe', {
        databaseHandle: databaseResponse.payload.handle,
        characteristicHandle: databaseResponse.payload.characteristics[0].handle
      })
    )
    subscriptionStream.push({ kind: 'value', value: { value: new Uint8Array(5000), delivery: 'notification' } })
    await flushAsyncWork()
    expectConsoleError('[ElectronRendererStreamRegistry] Stream item exceeded the configured IPC message limit:', {
      streamId: 'subscription-5'
    })
    expect(subscriptionRemove).toHaveBeenCalledTimes(1)
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .subscriptions.has(subscriptionResponse.payload.handle)
    ).toBe(false)
    const terminalEvents = sender.sent.filter(({ event }) => event.item.kind === 'terminal')
    expect(terminalEvents).toHaveLength(2)
    expect(terminalEvents.map(({ event }) => event.item.reason)).toEqual(
      expect.arrayContaining(['source-failed', 'ipc-message-too-large'])
    )
    await current.binding.destroy()
  })

  test('bounds a frozen renderer event backlog, then terminalizes and cleans its subscription', async () => {
    const stream = createControlledStream()
    const removed = deferred()
    const subscription = {
      values: stream,
      remove: jest.fn(async () => {
        stream.close()
        removed.resolve()
        return released()
      })
    }
    const connection = createConnection('peer-frozen', createDatabase(subscription))
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-frozen', 'window-frozen', 'session-frozen')
    const renderer = await bootstrap(current, sender)
    const connectionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-frozen' })
    )
    const databaseResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.discover', { connectionHandle: connectionResponse.payload.handle })
    )
    const subscriptionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.subscribe', {
        databaseHandle: databaseResponse.payload.handle,
        characteristicHandle: databaseResponse.payload.characteristics[0].handle
      })
    )
    for (let index = 0; index < 129; index += 1) {
      stream.push({ kind: 'value', value: { value: new Uint8Array([index]), delivery: 'notification' } })
    }
    await removed.promise
    await flushAsyncWork()
    expectConsoleError('[ElectronMainBleBinding] Renderer event budget exhausted:', {
      rendererLeaseId: 'renderer-lease-1',
      streamId: 'subscription-4',
      terminal: false
    })
    const events = sender.sent.map(({ event }) => event)
    expect(events.filter(event => event.item.kind === 'value')).toHaveLength(128)
    expect(events.filter(event => event.item.kind === 'terminal')).toHaveLength(1)
    expect(events.find(event => event.item.kind === 'terminal').item.reason).toBe('renderer-backpressure')
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .subscriptions.has(subscriptionResponse.payload.handle)
    ).toBe(false)
    await current.binding.destroy()
  })

  test('releases resources after a WebContents delivery failure without waiting on the failed stream pump', async () => {
    const stream = createControlledStream()
    const subscription = {
      values: stream,
      remove: jest.fn(async () => {
        stream.close()
        return released()
      })
    }
    const disconnect = jest.fn(async () => released())
    const connection = createConnection('peer-delivery-failure', createDatabase(subscription), disconnect)
    const current = createMainFixture({ connect: jest.fn(async () => connection) })
    const sender = createSender('client-delivery-failure', 'window-delivery-failure', 'session-delivery-failure')
    const deliveryFailure = new Error('WebContents has stopped accepting events')
    sender.send = jest.fn(() => {
      throw deliveryFailure
    })
    const renderer = await bootstrap(current, sender)
    const connectionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'connection.connect', { peerId: 'peer-delivery-failure' })
    )
    const databaseResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 2, 'gatt.discover', { connectionHandle: connectionResponse.payload.handle })
    )
    await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'gatt.subscribe', {
        databaseHandle: databaseResponse.payload.handle,
        characteristicHandle: databaseResponse.payload.characteristics[0].handle
      })
    )
    stream.push({ kind: 'value', value: { value: new Uint8Array([1]), delivery: 'notification' } })
    await flushAsyncWork()
    expectConsoleError('[ElectronMainBleBinding] Event delivery failed; releasing renderer resources:', {
      rendererLeaseId: 'renderer-lease-1',
      error: deliveryFailure
    })
    // The failed delivery starts an authoritative renderer release. Join that
    // release rather than assuming a fixed number of microtasks has reached
    // subscription cleanup; this does not wait for the stream pump itself.
    await awaitRendererRetirement(current.binding)
    expect(subscription.remove).toHaveBeenCalledTimes(1)
    // Destroy joins the already-owned renderer release; a fixed microtask count
    // does not establish that its asynchronous cleanup has settled.
    await expect(current.binding.destroy()).resolves.toEqual(released())
    expect(disconnect).toHaveBeenCalledTimes(1)
    expect(current.router.resources.has(String(renderer.rendererLease.leaseId))).toBe(false)
  })

  test('retains failed stop and unsubscribe resources for explicit retry ownership', async () => {
    const scanStream = createControlledStream()
    const scanStop = jest
      .fn()
      .mockResolvedValueOnce(failed('scan'))
      .mockImplementationOnce(async () => {
        scanStream.close()
        return released()
      })
    const subscriptionStream = createControlledStream()
    const subscriptionRemove = jest
      .fn()
      .mockResolvedValueOnce(failed('subscription'))
      .mockImplementationOnce(async () => {
        subscriptionStream.close()
        return released()
      })
    const subscription = { values: subscriptionStream, remove: subscriptionRemove }
    const connection = createConnection('peer-retry', createDatabase(subscription))
    const current = createMainFixture({
      connect: jest.fn(async () => connection),
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-retry', 'window-retry', 'session-retry')
    const renderer = await bootstrap(current, sender)
    const scanResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 1, 'scan.start', {
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      })
    )
    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 2, 'scan.stop', { scanHandle: scanResponse.payload.handle })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'release-failed' } })
    expect(
      current.router.resources.get(String(renderer.rendererLease.leaseId)).scans.has(scanResponse.payload.handle)
    ).toBe(true)
    await current.port.handler(
      { sender },
      commandRequest(current, renderer, 3, 'scan.stop', { scanHandle: scanResponse.payload.handle })
    )
    expect(
      current.router.resources.get(String(renderer.rendererLease.leaseId)).scans.has(scanResponse.payload.handle)
    ).toBe(false)

    const connectionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 4, 'connection.connect', { peerId: 'peer-retry' })
    )
    const databaseResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 5, 'gatt.discover', { connectionHandle: connectionResponse.payload.handle })
    )
    const subscriptionResponse = await current.port.handler(
      { sender },
      commandRequest(current, renderer, 6, 'gatt.subscribe', {
        databaseHandle: databaseResponse.payload.handle,
        characteristicHandle: databaseResponse.payload.characteristics[0].handle
      })
    )
    await expect(
      current.port.handler(
        { sender },
        commandRequest(current, renderer, 7, 'gatt.unsubscribe', {
          subscriptionHandle: subscriptionResponse.payload.handle
        })
      )
    ).resolves.toMatchObject({ kind: 'route', payload: { state: 'release-failed' } })
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .subscriptions.has(subscriptionResponse.payload.handle)
    ).toBe(true)
    await current.port.handler(
      { sender },
      commandRequest(current, renderer, 8, 'gatt.unsubscribe', {
        subscriptionHandle: subscriptionResponse.payload.handle
      })
    )
    expect(
      current.router.resources
        .get(String(renderer.rendererLease.leaseId))
        .subscriptions.has(subscriptionResponse.payload.handle)
    ).toBe(false)
    await current.binding.destroy()
  })

  test('keeps the renderer client retryable when its release transport fails', async () => {
    const listeners = []
    const bootstrapValue = {
      attachment: attachment(),
      attachmentId: opaqueId('retry-attachment', 'attachment', 'renderer'),
      versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
      capabilities: emptyCapabilitySnapshot(attachment()),
      renderer: {
        clientId: opaqueId('retry-client', 'client', 'renderer:retry'),
        windowScope: 'retry-window',
        sessionScope: 'retry-session'
      },
      rendererLease: rendererLease('racing-client')
    }
    const releaseTransportFailure = new Error('preload transport unavailable')
    const transport = {
      invoke: jest
        .fn()
        .mockResolvedValueOnce({ kind: 'bootstrap', bootstrap: bootstrapValue })
        .mockRejectedValueOnce(releaseTransportFailure)
        .mockResolvedValueOnce({ kind: 'release', cleanup: released() }),
      async acknowledge() {
        return { kind: 'event.ack' }
      },
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    await client.initialize()
    await expect(client.destroy()).rejects.toThrow('preload transport unavailable')
    expectConsoleError('[ElectronRendererBleClient] Release failed; client remains retryable:', releaseTransportFailure)
    expect(listeners).toHaveLength(1)
    await expect(client.destroy()).resolves.toEqual(released())
    expect(listeners).toEqual([])
  })

  test('coalesces concurrent bootstrap and releases main ownership when destroy races initialization', async () => {
    const listeners = []
    const bootstrapResult = deferred()
    const bootstrapValue = {
      attachment: attachment(),
      attachmentId: opaqueId('racing-attachment', 'attachment', 'renderer'),
      versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
      capabilities: emptyCapabilitySnapshot(attachment()),
      renderer: {
        clientId: opaqueId('racing-client', 'client', 'renderer:racing'),
        windowScope: 'racing-window',
        sessionScope: 'racing-session'
      },
      rendererLease: rendererLease('racing-client')
    }
    const transport = {
      invoke: jest.fn(async request => {
        if (request.kind === 'bootstrap') {
          return bootstrapResult.promise
        }
        expect(request).toEqual({ kind: 'release', rendererLease: bootstrapValue.rendererLease })
        return { kind: 'release', cleanup: released() }
      }),
      async acknowledge() {
        return { kind: 'event.ack' }
      },
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    const firstInitialization = client.initialize()
    const secondInitialization = client.initialize()
    expect(transport.invoke).toHaveBeenCalledTimes(1)

    const destruction = client.destroy()
    bootstrapResult.resolve({ kind: 'bootstrap', bootstrap: bootstrapValue })

    await expect(firstInitialization).rejects.toMatchObject({ normalized: { code: 'lifecycle.invalid-state' } })
    await expect(secondInitialization).rejects.toMatchObject({ normalized: { code: 'lifecycle.invalid-state' } })
    await expect(destruction).resolves.toEqual(released())
    expect(transport.invoke).toHaveBeenCalledTimes(2)
    expect(listeners).toEqual([])
  })

  test('retains release-race events and acknowledges them only when failed cleanup restores the client', async () => {
    const listeners = []
    const releaseResult = deferred()
    const bootstrapValue = {
      attachment: attachment(),
      attachmentId: opaqueId('event-race-attachment', 'attachment', 'renderer'),
      versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
      capabilities: emptyCapabilitySnapshot(attachment()),
      renderer: {
        clientId: opaqueId('event-race-client', 'client', 'renderer:event-race'),
        windowScope: 'event-race-window',
        sessionScope: 'event-race-session'
      },
      rendererLease: rendererLease('event-race-client')
    }
    const transport = {
      invoke: jest
        .fn()
        .mockResolvedValueOnce({ kind: 'bootstrap', bootstrap: bootstrapValue })
        .mockImplementationOnce(async () => releaseResult.promise)
        .mockResolvedValueOnce({ kind: 'release', cleanup: released() }),
      acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    await client.initialize()
    const destruction = client.destroy()
    listeners[0]({
      rendererLease: bootstrapValue.rendererLease,
      eventId: 'event-during-release',
      streamId: 'scan-1',
      item: { kind: 'observation', rssi: -42 }
    })
    expect(transport.acknowledge).not.toHaveBeenCalled()

    releaseResult.resolve({ kind: 'release', cleanup: failed('renderer') })
    await expect(destruction).resolves.toEqual(failed('renderer'))
    expect(transport.acknowledge).toHaveBeenCalledWith(bootstrapValue.rendererLease, 'event-during-release')
    const iterator = client.events[Symbol.asyncIterator]()
    await expect(iterator.next()).resolves.toMatchObject({
      done: false,
      value: { kind: 'value', value: { streamId: 'scan-1', item: { rssi: -42 } } }
    })

    await expect(client.destroy()).resolves.toEqual(released())
    expect(listeners).toEqual([])
  })

  test('terminalizes lifecycle subscriptions after mixed main release cleanup and retries without a double detach', async () => {
    const firstLifecycleStream = createConnectionLifecycleStream()
    const secondLifecycleStream = createConnectionLifecycleStream()
    const scanStream = createControlledStream()
    const scanStop = jest.fn().mockResolvedValueOnce(failed('scan')).mockResolvedValueOnce(released())
    const firstConnection = createConnection(
      'peer-partial-release-first',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      firstLifecycleStream
    )
    const secondConnection = createConnection(
      'peer-partial-release-second',
      createDatabase({ values: createControlledStream(), remove: jest.fn(async () => released()) }),
      jest.fn(async () => released()),
      secondLifecycleStream
    )
    const connections = [firstConnection, secondConnection]
    const current = createMainFixture({
      connect: jest.fn(async () => {
        const connection = connections.shift()
        if (connection === undefined) {
          throw new Error('unexpected connection request')
        }
        return connection
      }),
      scan: jest.fn(async () => ({ observations: scanStream, stop: scanStop }))
    })
    const sender = createSender('client-partial-release', 'window-partial-release', 'session-partial-release')
    const listeners = []
    sender.send = (channel, event) => {
      sender.sent.push({ channel, event })
      for (const listener of listeners) {
        listener(event)
      }
    }
    const transport = {
      invoke: jest.fn(request => current.port.handler({ sender }, request)),
      acknowledge: (rendererLease, eventId) =>
        current.port.handler({ sender }, { kind: 'event.ack', rendererLease, eventId }),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    const firstConnectionReceipt = await client.request({
      command: 'connection.connect',
      payload: { peerId: 'peer-partial-release-first', deadline: null },
      binaryPayload: null,
      signal: null
    })
    const staleSubscription = await client.subscribeConnectionEvents(firstConnectionReceipt.payload.handle)
    firstLifecycleStream.push({
      kind: 'overflow',
      policy: 'drop-oldest',
      droppedItems: 7,
      droppedBytes: 29,
      replacedItems: 3
    })
    await flushAsyncWork()
    expect(client.connectionEventSubscriptions.get(staleSubscription.handle).stream.overflowCounters()).toEqual({
      droppedItems: 7,
      droppedBytes: 29,
      replacedItems: 3
    })
    await client.request({
      command: 'scan.start',
      payload: {
        query: normalizeScanQuery(),
        serviceUuids: [],
        manufacturerData: [],
        localNamePrefix: null,
        deadline: null
      },
      binaryPayload: null,
      signal: null
    })

    await expect(client.destroy()).resolves.toMatchObject({ state: 'release-failed' })
    await expect(staleSubscription.events[Symbol.asyncIterator]().next()).resolves.toEqual({
      done: false,
      value: {
        kind: 'terminal',
        reason: 'source-failed',
        droppedItems: 0,
        droppedBytes: 0,
        replacedItems: 0
      }
    })
    expect(firstLifecycleStream.returnCount()).toBe(1)
    expect(client.connectionEventSubscriptions).toHaveProperty('size', 0)
    await expect(staleSubscription.unsubscribe()).resolves.toEqual({ state: 'released', failureCount: 0 })

    const secondConnectionReceipt = await client.request({
      command: 'connection.connect',
      payload: { peerId: 'peer-partial-release-second', deadline: null },
      binaryPayload: null,
      signal: null
    })
    const replacementSubscription = await client.subscribeConnectionEvents(secondConnectionReceipt.payload.handle)
    expect(replacementSubscription.handle).toBe('connection-events-client-2')

    await expect(client.destroy()).resolves.toEqual(released())
    expect(firstLifecycleStream.returnCount()).toBe(1)
    expect(secondLifecycleStream.returnCount()).toBe(1)
    expect(scanStop).toHaveBeenCalledTimes(2)
    const directLifecycleDetachRoutes = transport.invoke.mock.calls.filter(
      ([request]) => request.kind === 'route' && request.envelope.command === 'connection.events.unsubscribe'
    )
    expect(directLifecycleDetachRoutes).toEqual([])
    expect(client.connectionEventSubscriptions).toHaveProperty('size', 0)
    await current.binding.destroy()
  })

  test('discards release-race events without stale acknowledgements after successful main cleanup', async () => {
    const listeners = []
    const releaseResult = deferred()
    const bootstrapValue = {
      attachment: attachment(),
      attachmentId: opaqueId('released-event-attachment', 'attachment', 'renderer'),
      versions: { ...versions(), ipcProtocol: negotiated('ipc-protocol') },
      capabilities: emptyCapabilitySnapshot(attachment()),
      renderer: {
        clientId: opaqueId('released-event-client', 'client', 'renderer:released-event'),
        windowScope: 'released-event-window',
        sessionScope: 'released-event-session'
      },
      rendererLease: rendererLease('released-event-client')
    }
    const transport = {
      invoke: jest
        .fn()
        .mockResolvedValueOnce({ kind: 'bootstrap', bootstrap: bootstrapValue })
        .mockImplementationOnce(async () => releaseResult.promise),
      acknowledge: jest.fn(async () => ({ kind: 'event.ack' })),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      }
    }
    const client = new ElectronRendererBleClient(transport)
    await client.initialize()
    const destruction = client.destroy()
    listeners[0]({
      rendererLease: bootstrapValue.rendererLease,
      eventId: 'released-event',
      streamId: 'scan-released',
      item: { kind: 'observation', rssi: -51 }
    })
    releaseResult.resolve({ kind: 'release', cleanup: released() })

    await expect(destruction).resolves.toEqual(released())
    expect(transport.acknowledge).not.toHaveBeenCalled()
    expect(listeners).toEqual([])
    const iterator = client.events[Symbol.asyncIterator]()
    await expect(iterator.next()).resolves.toMatchObject({
      done: false,
      value: { kind: 'terminal', reason: 'owner-released' }
    })
  })

  test('returns a stale renderer ownership denial as a normalized IPC response', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-typed-stale-failure',
      'window-typed-stale-failure',
      'session-typed-stale-failure'
    )
    const renderer = await bootstrap(current, sender)

    await expect(
      current.port.handler({ sender }, { kind: 'release', rendererLease: renderer.rendererLease })
    ).resolves.toEqual({ kind: 'release', cleanup: released() })

    await expect(current.port.handler({ sender }, routeRequest(current, renderer, 1))).resolves.toEqual({
      kind: 'failure',
      error: {
        code: 'ownership.denied',
        domain: 'ipc',
        operation: 'electron-main-arbiter.renderer-registration',
        platform: null,
        retryability: 'never'
      }
    })
    await current.binding.destroy()
  })

  test('normalizes unexpected IPC handler exceptions without exposing the thrown object', async () => {
    const current = createMainFixture()
    const sender = createSender(
      'client-unexpected-ipc-failure',
      'window-unexpected-ipc-failure',
      'session-unexpected-ipc-failure'
    )
    const unexpected = new Error('native IPC details must not cross the preload boundary')
    jest.spyOn(current.router, 'validateRequest').mockImplementation(() => {
      throw unexpected
    })

    await expect(
      current.port.handler({ sender }, { kind: 'bootstrap', offer: IPC_CLIENT_COMPATIBILITY_OFFER })
    ).resolves.toEqual({
      kind: 'failure',
      error: {
        code: 'platform.failure',
        domain: 'ipc',
        operation: 'electron-main-binding.ipc-handler',
        platform: {
          domain: 'electron-ipc',
          code: 'unexpected-handler-error',
          safeMessage: 'The Electron main process could not complete the BLE request.',
          metadata: { requestKind: 'bootstrap' }
        },
        retryability: 'never'
      }
    })
    expectConsoleError('[ElectronMainBleBinding] IPC request failed:', {
      functionName: 'ElectronMainBleBinding.handleIpcRequest',
      operation: 'bootstrap',
      error: unexpected
    })
    await current.binding.destroy()
  })

  test('rehydrates failure responses into contract errors for bootstrap, route, and release', async () => {
    const normalizedOwnershipFailure = {
      code: 'ownership.denied',
      domain: 'ipc',
      operation: 'electron-main-arbiter.renderer-registration',
      platform: null,
      retryability: 'never'
    }
    const bootstrapFailureTransport = {
      invoke: jest.fn(async () => ({ kind: 'failure', error: normalizedOwnershipFailure })),
      async acknowledge() {},
      subscribe() {
        return () => undefined
      }
    }
    const bootstrapFailureClient = new ElectronRendererBleClient(bootstrapFailureTransport)
    const bootstrapFailure = await bootstrapFailureClient.initialize().catch(error => error)
    expect(bootstrapFailure).toBeInstanceOf(BackendContractError)
    expect(bootstrapFailure).toMatchObject({ normalized: normalizedOwnershipFailure })
    expect(bootstrapFailureTransport.invoke).toHaveBeenCalledWith({
      kind: 'bootstrap',
      offer: IPC_CLIENT_COMPATIBILITY_OFFER
    })

    const routeBootstrap = rendererBootstrap('typed-route-failure')
    const routeFailureTransport = {
      invoke: jest
        .fn()
        .mockResolvedValueOnce({ kind: 'bootstrap', bootstrap: routeBootstrap })
        .mockResolvedValueOnce({ kind: 'failure', error: normalizedOwnershipFailure })
        .mockResolvedValueOnce({ kind: 'release', cleanup: released() }),
      async acknowledge() {},
      subscribe() {
        return () => undefined
      }
    }
    const routeFailureClient = new ElectronRendererBleClient(routeFailureTransport)
    const routeFailure = await routeFailureClient
      .request({ command: 'scan.start', payload: {}, binaryPayload: null, signal: null })
      .catch(error => error)
    expect(routeFailure).toBeInstanceOf(BackendContractError)
    expect(routeFailure).toMatchObject({ normalized: normalizedOwnershipFailure })
    expect(routeFailureTransport.invoke).toHaveBeenCalledTimes(2)
    expect(routeFailureTransport.invoke.mock.calls.map(([request]) => request.kind)).toEqual(['bootstrap', 'route'])
    await expect(routeFailureClient.destroy()).resolves.toEqual(released())

    const releaseBootstrap = rendererBootstrap('typed-release-failure')
    const releaseFailureTransport = {
      invoke: jest
        .fn()
        .mockResolvedValueOnce({ kind: 'bootstrap', bootstrap: releaseBootstrap })
        .mockResolvedValueOnce({ kind: 'failure', error: normalizedOwnershipFailure })
        .mockResolvedValueOnce({ kind: 'release', cleanup: released() }),
      async acknowledge() {},
      subscribe() {
        return () => undefined
      }
    }
    const releaseFailureClient = new ElectronRendererBleClient(releaseFailureTransport)
    await releaseFailureClient.initialize()
    const releaseFailure = await releaseFailureClient.destroy().catch(error => error)
    expect(releaseFailure).toBeInstanceOf(BackendContractError)
    expect(releaseFailure).toMatchObject({ normalized: normalizedOwnershipFailure })
    expectConsoleError('[ElectronRendererBleClient] Release failed; client remains retryable:', releaseFailure)
    await expect(releaseFailureClient.destroy()).resolves.toEqual(released())
  })

  test('releases a host lease when renderer bootstrap validation fails after allocation', async () => {
    const invalidBootstrap = rendererBootstrap('malformed-bootstrap-cleanup')
    invalidBootstrap.versions.ipcProtocol.selected = { axis: 'ipc-protocol', value: 99 }
    const transport = {
      invoke: jest.fn(async request => {
        if (request.kind === 'bootstrap') return { kind: 'bootstrap', bootstrap: invalidBootstrap }
        if (request.kind === 'release') return { kind: 'release', cleanup: released() }
        throw new Error(`unexpected request ${request.kind}`)
      }),
      acknowledge: async () => ({ kind: 'event.ack' }),
      subscribe: () => () => undefined
    }
    const client = new ElectronRendererBleClient(transport)
    await expect(client.initialize()).rejects.toMatchObject({ normalized: { code: 'protocol.incompatible' } })
    expect(transport.invoke.mock.calls.map(([request]) => request.kind)).toEqual(['bootstrap', 'release'])
  })
})

describe('Electron operation-owned rollback and completed priority requests', () => {
  test.each(['deadline', 'abort', 'within-budget'])(
    '%s read cannot roll back a successful concurrent connection or database',
    async outcome => {
      let now = 0
      const read = deferred(),
        entered = deferred()
      const a = {
        ...createConnection('rollback-a', createDatabase()),
        readRssi: async () => {
          entered.resolve()
          return read.promise
        }
      }
      const writer = { mtuBytes: 64, close: jest.fn(async () => released()) }
      const bDatabase = { ...createDatabase(), acquireWrite: jest.fn(async () => writer) }
      const b = createConnection('rollback-b', bDatabase)
      const current = createMainFixture({ monotonicNow: () => now, connect: async peer => (peer === a.peerId ? a : b) })
      const sender = createSender('owned-rollback', 'owned-window', 'owned-session')
      const renderer = await bootstrap(current, sender)
      const route = (ordinal, command, payload) =>
        current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
      try {
        const openedA = await route(1, 'connection.connect', { peerId: a.peerId })
        const pending = route(2, 'connection.rssi', { connectionHandle: openedA.payload.handle, budgetMs: 10 })
        await entered.promise
        const openedB = await route(3, 'connection.connect', { peerId: b.peerId })
        const databaseB = await route(4, 'gatt.discover', { connectionHandle: openedB.payload.handle })
        expect(databaseB.kind).toBe('route')
        const acquiredB = await route(7, 'gatt.acquire-write', {
          databaseHandle: databaseB.payload.handle,
          characteristicHandle: databaseB.payload.characteristics[0].handle
        })
        expect(acquiredB.kind).toBe('route')
        if (outcome === 'abort') await route(5, 'operation.cancel', { targetCorrelation: 'operation-2' })
        now = outcome === 'deadline' ? 11 : 9
        read.resolve({ rssi: -42, ...(outcome === 'oversized' ? { nativeDetail: 'x'.repeat(8192) } : {}) })
        const result = await pending
        expect(result.kind).toBe(outcome === 'within-budget' ? 'route' : 'failure')
        expect(b.disconnect).not.toHaveBeenCalled()
        expect(writer.close).not.toHaveBeenCalled()
        expect(await route(6, 'gatt.discover', { connectionHandle: openedB.payload.handle })).toMatchObject({
          kind: 'route'
        })
      } finally {
        await current.binding.destroy()
        await current.router.destroy()
      }
    }
  )

  test.each([
    [true, 'deadline'],
    [false, 'deadline'],
    [true, 'abort'],
    [false, 'abort']
  ])('priority reports settled accepted=%s after %s', async (accepted, outcome) => {
    let now = 0
    const completion = deferred(),
      entered = deferred()
    const connection = {
      ...createConnection('priority-owner', createDatabase()),
      requestPriority: jest.fn(async () => {
        entered.resolve()
        await completion.promise
        return { accepted }
      })
    }
    const current = createMainFixture({ monotonicNow: () => now, connect: async () => connection })
    const sender = createSender('priority-owner', 'priority-window', 'priority-session')
    const renderer = await bootstrap(current, sender)
    const route = (ordinal, command, payload) =>
      current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
    try {
      const opened = await route(1, 'connection.connect', { peerId: connection.peerId })
      const pending = route(2, 'connection.request-priority', {
        connectionHandle: opened.payload.handle,
        priority: 'high-throughput',
        budgetMs: 10
      })
      await entered.promise
      if (outcome === 'abort') await route(3, 'operation.cancel', { targetCorrelation: 'operation-2' })
      now = outcome === 'deadline' ? 11 : 9
      completion.resolve()
      expect(await pending).toMatchObject({ kind: 'route', payload: { accepted } })
      expect(connection.requestPriority).toHaveBeenCalledTimes(1)
    } finally {
      await current.binding.destroy()
      await current.router.destroy()
    }
  })
})

test('oversized discovery rolls back only its own database, preserving concurrent connection and child database', async () => {
  const snapshot = deferred(),
    entered = deferred()
  const aDatabase = {
    snapshot: async () => {
      entered.resolve()
      return snapshot.promise
    }
  }
  const a = createConnection('oversized-a', aDatabase)
  const b = createConnection('oversized-b', createDatabase())
  const current = createMainFixture({ connect: async peer => (peer === a.peerId ? a : b) })
  const sender = createSender('oversized-owner', 'oversized-window', 'oversized-session')
  const renderer = await bootstrap(current, sender)
  const route = (ordinal, command, payload) =>
    current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
  try {
    const openedA = await route(1, 'connection.connect', { peerId: a.peerId })
    const pending = route(2, 'gatt.discover', { connectionHandle: openedA.payload.handle })
    await entered.promise
    const openedB = await route(3, 'connection.connect', { peerId: b.peerId })
    const databaseB = await route(4, 'gatt.discover', { connectionHandle: openedB.payload.handle })
    snapshot.resolve({ characteristics: Array.from({ length: 128 }, () => ({ path: characteristicPath() })) })
    expect(await pending).toMatchObject({ kind: 'failure', error: { code: 'bytes.too-large' } })
    expect(b.disconnect).not.toHaveBeenCalled()
    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    expect(resources.databases.has(databaseB.payload.handle)).toBe(true)
    expect(resources.databases.size).toBe(1)
    expect(await route(5, 'gatt.discover', { connectionHandle: openedB.payload.handle })).toMatchObject({
      kind: 'route'
    })
  } finally {
    await current.binding.destroy()
    await current.router.destroy()
  }
})

test('failed provisional connection cleanup retains only its own debt and retries without releasing a successful concurrent owner', async () => {
  let now = 0
  const admission = deferred(),
    entered = deferred(),
    cleanupRetry = deferred()
  const disconnectA = jest
    .fn()
    .mockResolvedValueOnce(failed('connection'))
    .mockImplementationOnce(() => cleanupRetry.promise)
    .mockResolvedValue(released())
  const a = createConnection('debt-a', createDatabase(), disconnectA)
  const b = createConnection('debt-b', createDatabase())
  const current = createMainFixture({
    monotonicNow: () => now,
    connect: async peer => {
      if (peer === a.peerId) {
        entered.resolve()
        return admission.promise
      }
      return b
    }
  })
  const sender = createSender('debt-owner', 'debt-window', 'debt-session')
  const renderer = await bootstrap(current, sender)
  const route = (ordinal, command, payload) =>
    current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
  try {
    const pending = route(1, 'connection.connect', { peerId: a.peerId, budgetMs: 10 })
    await entered.promise
    const openedB = await route(2, 'connection.connect', { peerId: b.peerId })
    now = 11
    admission.resolve(a)
    expect(await pending).toMatchObject({
      kind: 'failure',
      error: { operation: 'electron-main-router.rollback-release-required' }
    })
    expectConsoleErrorMatching(
      '[ElectronMainBleRouter] Connection rollback failed after oversized response:',
      expect.objectContaining({ cleanup: expect.objectContaining({ state: 'release-failed' }) })
    )
    expect(b.disconnect).not.toHaveBeenCalled()
    const resources = current.router.resources.get(String(renderer.rendererLease.leaseId))
    expect(resources.pendingRollbacks.size).toBe(1)
    expect(await route(3, 'gatt.discover', { connectionHandle: openedB.payload.handle })).toMatchObject({
      kind: 'route'
    })
    expect(resources.pendingRollbacks.size).toBe(1)
    cleanupRetry.resolve(released())
    await resources.rollbackRetry
    expect(resources.pendingRollbacks.size).toBe(0)
    expect(disconnectA).toHaveBeenCalledTimes(2)
    expect(b.disconnect).not.toHaveBeenCalled()
  } finally {
    await current.binding.destroy()
    await current.router.destroy()
  }
})

test('pre-admission cancellation prevents a priority dispatch', async () => {
  const connection = {
    ...createConnection('pre-cancel-priority', createDatabase()),
    requestPriority: jest.fn(async () => ({ accepted: true }))
  }
  const current = createMainFixture({ monotonicNow: () => 0, connect: async () => connection })
  const sender = createSender('pre-cancel-priority', 'pre-window', 'pre-session')
  const renderer = await bootstrap(current, sender)
  const route = (ordinal, command, payload) =>
    current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
  try {
    const opened = await route(1, 'connection.connect', { peerId: connection.peerId })
    await route(2, 'operation.cancel', { targetCorrelation: 'operation-3' })
    expect(
      await route(3, 'connection.request-priority', { connectionHandle: opened.payload.handle, priority: 'balanced' })
    ).toMatchObject({ kind: 'failure', error: { code: 'operation.aborted' } })
    expect(connection.requestPriority).not.toHaveBeenCalled()
  } finally {
    await current.binding.destroy()
    await current.router.destroy()
  }
})

test.each([
  ['connection.write-readiness.subscribe', 'writeReadinessHandle', 'writeWithoutResponseReadiness'],
  ['connection.parameters.subscribe', 'parameterEventsHandle', 'parameterEvents']
])('concurrent %s handle admission cannot overwrite another native owner', async (command, handleKey, method) => {
  const opening = deferred(),
    entered = deferred(),
    events = createConnectionLifecycleStream()
  const opened = {
    events,
    close: jest.fn(async () => {
      events.close()
      return released()
    })
  }
  const connection = {
    ...createConnection('reserved-watch', createDatabase()),
    [method]: jest.fn(async () => {
      entered.resolve()
      return opening.promise
    })
  }
  const current = createMainFixture({ monotonicNow: () => 0, connect: async () => connection })
  const sender = createSender('reserved-watch', 'reserved-window', 'reserved-session')
  const renderer = await bootstrap(current, sender)
  const route = (ordinal, routedCommand, payload) =>
    current.port.handler({ sender }, commandRequest(current, renderer, ordinal, routedCommand, payload))
  try {
    const linked = await route(1, 'connection.connect', { peerId: connection.peerId })
    const payload = { connectionHandle: linked.payload.handle, [handleKey]: 'reserved-watch-1' }
    const first = route(2, command, payload)
    await entered.promise
    expect(await route(3, command, payload)).toMatchObject({ kind: 'failure', error: { code: 'protocol.violation' } })
    expect(connection[method]).toHaveBeenCalledTimes(1)
    opening.resolve(opened)
    expect(await first).toMatchObject({ kind: 'route' })
    expect(opened.close).not.toHaveBeenCalled()
  } finally {
    await current.binding.destroy()
    await current.router.destroy()
  }
})

test('snapshot rejection compensates the database admitted before serialization', async () => {
  const database = {
    snapshot: jest.fn(async () => {
      throw new BackendContractError({
        code: 'platform.failure',
        domain: 'gatt',
        operation: 'test.snapshot',
        platform: null,
        retryability: 'never'
      })
    })
  }
  const connection = createConnection('snapshot-owner', database)
  const current = createMainFixture({ connect: async () => connection })
  const sender = createSender('snapshot-owner', 'snapshot-window', 'snapshot-session')
  const renderer = await bootstrap(current, sender)
  const route = (ordinal, command, payload) =>
    current.port.handler({ sender }, commandRequest(current, renderer, ordinal, command, payload))
  const compensation = jest.spyOn(current.router, 'rollbackOperationResources')
  try {
    const linked = await route(1, 'connection.connect', { peerId: connection.peerId })
    expect(await route(2, 'gatt.discover', { connectionHandle: linked.payload.handle })).toMatchObject({
      kind: 'failure',
      error: { operation: 'test.snapshot' }
    })
    const journal = compensation.mock.calls.at(-1)[1]
    expect(journal.databases.size).toBe(1)
    expect(current.router.resources.get(String(renderer.rendererLease.leaseId)).databases.size).toBe(0)
    expect(connection.disconnect).not.toHaveBeenCalled()
  } finally {
    await current.binding.destroy()
    await current.router.destroy()
  }
})

test.each(['manufacturer', 'name'])(
  'authenticated Electron public filtering preserves %s capture ordering through full observation cloning',
  async fact => {
    const scanStream = createControlledStream()
    const current = createMainFixture({
      scan: jest.fn(async () => ({
        observations: scanStream,
        stop: async () => {
          scanStream.close()
          return released()
        }
      }))
    })
    const sender = createSender('capture-client', 'capture-window', 'capture-session')
    const listeners = []
    const originalSend = sender.send
    sender.send = (channel, event) => {
      originalSend.call(sender, channel, event)
      for (const listener of [...listeners]) listener(event)
    }
    const manager = await createElectronRendererBleManager({
      transport: {
        invoke: request => current.port.handler({ sender }, request),
        subscribe(listener) {
          listeners.push(listener)
          return () => listeners.splice(listeners.indexOf(listener), 1)
        },
        acknowledge: (rendererLease, eventId) =>
          current.port.handler({ sender }, { kind: 'event.ack', rendererLease, eventId })
      }
    })
    const present = value => ({ state: 'present', provenance: 'observed', value })
    const absent = () => ({ state: 'absent', provenance: 'not-provided', reason: 'not in this packet' })
    const scan = await manager.scan({
      duplicates: 'all',
      query: {
        anyOf: [
          {
            names: { exact: ['Capture target'] },
            manufacturerData: { all: [{ companyId: 107, dataPrefix: new Uint8Array([1]) }] }
          }
        ]
      }
    })
    const iterator = scan.observations[Symbol.asyncIterator]()
    try {
      const next = iterator.next()
      let ordinal = 0
      const packets =
        fact === 'manufacturer'
          ? [
              [200, null, [2]],
              [100, null, [1]],
              [300, 'Capture target', null],
              [400, null, [1]]
            ]
          : [
              [200, 'Other capture', null],
              [100, 'Capture target', null],
              [300, null, [1]],
              [400, 'Capture target', null]
            ]
      for (const [capture, name, bytes] of packets) {
        ordinal++
        scanStream.push({
          kind: 'value',
          value: {
            device: {
              id: 'capture-peer',
              backendInstanceId: 'electron-backend',
              scope: 'backend',
              stableAcrossRestarts: false,
              address: { value: 'capture-peer', type: 'opaque' }
            },
            provenance: 'platform-raw',
            origin: 'advertisement',
            sourceTimestamp: present({
              monotonicMs: capture,
              origin: 'platform',
              clockScope: 'capture-platform-epoch'
            }),
            receivedAtMonotonicMs: 20000 + ordinal,
            ingressOrdinal: ordinal,
            scanSessionId: 'capture-scan',
            localName: name === null ? absent() : present(name),
            rssi: present(-45),
            txPower: absent(),
            connectable: present(true),
            appearance: absent(),
            serviceUuids: present([]),
            solicitedServiceUuids: absent(),
            overflowServiceUuids: absent(),
            serviceData: present([]),
            manufacturerData: present(bytes === null ? [] : [{ companyIdentifier: 107, value: new Uint8Array(bytes) }]),
            rawRecord: absent(),
            scanResponseRecord: absent()
          }
        })
        await flushAsyncWork()
      }
      const item = (await next).value
      expect(item).toMatchObject({
        kind: 'value',
        value: { localName: 'Capture target', observedAtMonotonicMs: 20004 }
      })
      expect([...item.value.manufacturerData[0].data]).toEqual([1])
      expect(
        sender.sent
          .filter(({ event }) => event.item.kind === 'value')
          .map(({ event }) => event.item.value.sourceTimestamp.value)
      ).toEqual(
        [200, 100, 300, 400].map(monotonicMs => ({
          monotonicMs,
          origin: 'platform',
          clockScope: 'capture-platform-epoch'
        }))
      )
    } finally {
      await iterator.return()
      await scan.stop()
      await manager.destroy()
      await current.binding.destroy()
    }
  }
)

describe('real Electron process host', () => {
  // Jest reports only the test declaration when a native promise never
  // settles. Its teardown still runs, so no extra timer or retry is needed.
  let pending
  afterEach(() => {
    if (pending) {
      const elapsed = Math.round(performance.now() - pending.since)
      throw new Error(`Electron recording recovery stalled at ${pending.step} for ${elapsed} ms`)
    }
  })

  test('recovers recording after router and manager destruction', async () => {
    try {
      await recoverElectronRecording(step => {
        pending = { step, since: performance.now() }
      })
    } finally {
      pending = null
    }
  }, 30000)
})

async function recoverElectronRecording(mark) {
  mark('open desktop backend')
  const fs = require('node:fs')
  const os = require('node:os')
  const path = require('node:path')
  const {
    openBackend,
    observePeer,
    hrmServices,
    HRM_SERVICE,
    HRM_MEASUREMENT
  } = require('./helpers/desktop-rust-core-harness')
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'ubm-electron-process-'))
  const terminalEvidenceDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'ubm-electron-terminal-evidence-'))
  const { backend, stage } = await openBackend('corebluetooth', {
    terminalEvidenceStore: { directory: terminalEvidenceDirectory, maxBytes: '1048576' }
  })
  mark('initialize process host and recording directory')
  const host = await require('../src/desktop-process-host').createDesktopProcessHostFromBackend(backend, {
    now: () => performance.now()
  })
  let replacement
  try {
    expect(JSON.parse(await stage.continuationConfigureRecordingDirectory(directory)).ok).toBe(true)
    mark('observe peer and stage services')
    const peer = await observePeer(backend, stage)
    const services = hrmServices()
    services[0].characteristics[0].properties.write = true
    await stage.stageServices('peer-1', services)
    stage.stageGattSnapshotIdentity('peer-1', 'electron-process', '1', '1')
    mark('create original manager and renderer')
    const main = await host.createInternalManager()
    const current = createMainFixture({}, undefined, main)
    const sender = createSender('process-client', 'process-window', 'first')
    let startHandle
    let recoveryToken
    const transport = {
      invoke: async request => {
        if (request.kind === 'route') mark(request.envelope.command)
        const response = await current.port.handler({ sender }, request)
        if (request.kind === 'route' && request.envelope.command === 'gatt.ordered-recording.reserve')
          startHandle = response.payload.startHandle
        if (
          request.kind === 'route' &&
          request.envelope.command === 'gatt.ordered-recording.recovery' &&
          response.kind === 'route'
        )
          recoveryToken = response.payload.recoveryToken
        return response
      },
      subscribe: () => () => {},
      acknowledge: (rendererLease, eventId) =>
        current.port.handler({ sender }, { kind: 'event.ack', rendererLease, eventId })
    }
    const renderer = await createElectronRendererBleManager({ transport })
    const connection = await renderer.connect(String(peer))
    const database = await connection.discover()
    const characteristic = database.characteristic(HRM_SERVICE, HRM_MEASUREMENT)
    const recordingStart = database.reserveOrderedRecordingStart()
    const started = await recordingStart.start([{ memberId: 'heart', characteristic }], {
      recording: { id: 'electron-process', maxBytes: 1048576, maxRecords: 8 }
    })
    const recovery = stage.orderedRecordingReclaimSupported() ? recordingStart.recoveryHandle() : null
    expect(started).toMatchObject({ kind: 'started', receipt: { state: 'active' } })
    mark('destroy original renderer')
    expect(await renderer.destroy()).toMatchObject({ state: 'released' })
    mark('release original binding and manager')
    expect(await current.binding.destroy()).toMatchObject({ state: 'released' })
    expect(await main.destroy()).toMatchObject({ state: 'released' })

    expect(await stage.resourceCounters()).toMatchObject({ liveConnections: 1, liveConsumers: 1 })

    mark('create replacement manager and binding')
    replacement = await host.createInternalManager()
    const next = createMainFixture({}, undefined, replacement)
    const nextSender = createSender('process-client', 'process-window', 'first')
    const boot = await bootstrap(next, nextSender)
    mark('list retained starts and check recovery ownership')
    const listed = await next.port.handler(
      { sender: nextSender },
      commandRequest(next, boot, 1, 'gatt.ordered-recording.starts', {})
    )
    expect(listed.payload.starts).toMatchObject([{ startHandle, recordingId: 'electron-process' }])
    const foreign = createSender('process-client', 'foreign-window', 'replacement')
    const foreignBoot = await bootstrap(next, foreign)
    await expectIpcFailure(
      next.port.handler(
        { sender: foreign },
        commandRequest(next, foreignBoot, 1, 'gatt.ordered-recording.recovery', { startHandle })
      ),
      { code: 'ownership.denied' }
    )
    if (recoveryToken) {
      const foreignConnection = await replacement.connect(peer, { signal: null, deadline: null })
      const foreignDatabase = await foreignConnection.discover({ signal: null, deadline: null })
      const foreignResources = next.router.resources.get(String(foreignBoot.rendererLease.leaseId))
      foreignResources.connections.set('foreign-connection', foreignConnection)
      foreignResources.databases.set('foreign-db', {
        connectionHandle: 'foreign-connection',
        database: foreignDatabase,
        characteristics: new Map(),
        descriptors: new Map()
      })
      await expectIpcFailure(
        next.port.handler(
          { sender: foreign },
          commandRequest(next, foreignBoot, 2, 'gatt.ordered-recording.reclaim.reserve', {
            recoveryToken,
            callerKey: 'stolen',
            databaseHandle: 'foreign-db'
          })
        ),
        { code: 'ownership.denied' }
      )
    }

    const lostRecoveryResponses = new Set([
      'gatt.ordered-recording.reclaim.reserve',
      'gatt.ordered-recording.reclaim.commit',
      'gatt.ordered-recording.reclaim.forget-retirement'
    ])
    const nextTransport = {
      invoke: async request => {
        if (request.kind === 'route') mark(request.envelope.command)
        const response = await next.port.handler({ sender: nextSender }, request)
        if (
          request.kind === 'route' &&
          response.kind === 'route' &&
          lostRecoveryResponses.delete(request.envelope.command)
        )
          throw new Error('synthetic lost recovery response')
        return response
      },
      subscribe: () => () => {},
      acknowledge: (rendererLease, eventId) =>
        next.port.handler({ sender: nextSender }, { kind: 'event.ack', rendererLease, eventId })
    }
    mark('bootstrap replacement renderer')
    const replacementRenderer = await createElectronRendererBleManager({ transport: nextTransport })
    const nextConnection = await replacementRenderer.connect(String(peer))
    const nextDatabase = await nextConnection.discover()
    const target = nextDatabase.characteristic(HRM_SERVICE, HRM_MEASUREMENT)
    const stopAndRelease = async control => {
      let stopped
      for (let i = 0; i < 200; i++) {
        mark(`stop ordered recording (pass ${i + 1})`)
        stopped = await control.stopOrdered('electron-process')
        if (stopped.recording.state === 'finished' && stopped.hostCleanup.state === 'released') break
        mark('drain recording tail')
        const tail = await control.prepareOrdered('electron-process', { maxItems: 16, maxBytes: 4096 })
        if (tail.token) await control.acknowledge('electron-process', tail.token)
        await new Promise(resolve => setTimeout(resolve, 5))
      }
      expect(stopped).toMatchObject({ recording: { state: 'finished' }, hostCleanup: { state: 'released' } })
      mark('retire and verify recording start')
      await next.port.handler(
        { sender: nextSender },
        commandRequest(next, boot, 301, 'gatt.ordered-recording.retire', { startHandle })
      )
      expect(
        (
          await next.port.handler(
            { sender: nextSender },
            commandRequest(next, boot, 302, 'gatt.ordered-recording.starts', {})
          )
        ).payload.starts
      ).toEqual([])
      mark('release replacement renderer, binding and manager')
      await replacementRenderer.destroy()
      await next.binding.destroy()
      await replacement.destroy()
      expect((await stage.stagedRadioCalls()).filter(call => call === 'connect' || call === 'disconnect')).toEqual([
        'connect',
        'disconnect'
      ])
    }
    if (recovery === null) {
      expect(() => recordingStart.recoveryHandle()).toThrow('capability.unsupported')
      mark('open recording controls')
      await stopAndRelease(await host.continuation.recordings(directory))
      return
    }
    const reclaim = nextDatabase.reserveOrderedRecordingReclaim(recovery)
    await expect(reclaim.start()).rejects.toThrow('synthetic lost recovery response')
    let reclaimStatus = await reclaim.start()
    for (let i = 0; i < 200 && reclaimStatus.state === 'pending'; i++) {
      await new Promise(resolve => setTimeout(resolve, 5))
      reclaimStatus = await reclaim.status()
    }
    expect(reclaimStatus.state).toBe('ready')
    await expect(reclaim.commit()).rejects.toThrow('synthetic lost recovery response')
    expect((await reclaim.status()).mappingCommitted).toBe(true)
    let released = await reclaim.release()
    for (let i = 0; i < 200 && released.state === 'releasing'; i++) {
      await new Promise(resolve => setTimeout(resolve, 5))
      released = await reclaim.status()
    }
    expect(released.state).toBe('released')
    await expect(reclaim.retire()).rejects.toThrow('synthetic lost recovery response')
    await reclaim.retire()
    const marker = nextDatabase.reserveOrderedRecordingMarker('electron-process')
    let marked = await marker.start(target, new Uint8Array([9]), 'with-response')
    for (let i = 0; i < 200 && marked.state === 'pending'; i++) {
      await new Promise(resolve => setTimeout(resolve, 5))
      marked = await marker.status()
    }
    expect(marked.state).toBe('admitted')
    mark('open recording controls')
    const control = await host.continuation.recordings(directory)
    let page
    for (let i = 0; i < 200; i++) {
      page = await control.prepareOrdered('electron-process', { maxItems: 16, maxBytes: 4096 })
      if (page.records.length) break
      await new Promise(resolve => setTimeout(resolve, 5))
    }
    expect(page.records[0].record.kind).toBe('marker')
    await control.acknowledge('electron-process', page.token)
    stage.stageSettleMarkerWrite(started.receipt.collectionId, '0')
    await marker.forget()
    const canceled = nextDatabase.reserveOrderedRecordingMarker('electron-process')
    expect((await canceled.cancel()).state).toBe('not-admitted')
    await canceled.forget()
    await stage.stageNotification({
      peerId: 'peer-1',
      serviceUuid: HRM_SERVICE,
      serviceOccurrence: 0,
      characteristicUuid: HRM_MEASUREMENT,
      characteristicOccurrence: 0,
      value: Buffer.from([88])
    })
    let foundValue = false
    for (let i = 0; i < 200 && !foundValue; i++) {
      page = await control.prepareOrdered('electron-process', { maxItems: 16, maxBytes: 4096 })
      foundValue = page.records.some(item => item.record.kind === 'value')
      if (page.token) await control.acknowledge('electron-process', page.token)
      if (!foundValue) await new Promise(resolve => setTimeout(resolve, 5))
    }
    expect(foundValue).toBe(true)
    expect((await control.contextOrdered('electron-process')).members[0].publicMemberId).toBe('heart')
    await stopAndRelease(control)
  } finally {
    mark('destroy process host')
    await host.destroy()
    fs.rmSync(directory, { recursive: true, force: true })
    fs.rmSync(terminalEvidenceDirectory, { recursive: true, force: true })
  }
}

test('replacement reconciles an uncertain recording start before accessing its marker owner', async () => {
  const current = createMainFixture()
  const first = createSender('reconcile-client', 'reconcile-window', 'first')
  const boot = await bootstrap(current, first)
  const resources = current.router.resources.get(String(boot.rendererLease.leaseId))
  const receipt = {
    kind: 'started',
    receipt: {
      version: 1,
      recordingId: 'reconcile-recording',
      collectionId: '2',
      state: 'active',
      sourceGeneration: null,
      members: [
        { memberId: '0', acquisition: 'acquired', delivery: 'notification', cleanupReleased: false, cleanupError: null }
      ],
      setupFailure: null,
      fenceFailure: null,
      error: null,
      inspectionError: null,
      driverError: null
    }
  }
  const markerStatus = { state: 'not-admitted', error: null }
  const marker = {
    start: jest.fn(async () => markerStatus),
    status: jest.fn(async () => markerStatus),
    cancel: jest.fn(async () => markerStatus),
    forget: jest.fn(async () => undefined)
  }
  const handle = {
    start: jest.fn(async () => {
      throw contractError('operation.cancelled', 'gatt', 'test.start')
    }),
    status: jest.fn(async () => ({ state: 'result', result: receipt })),
    retire: jest.fn(async () => undefined),
    recoveryHandle: () => ({ kind: 'ordered-recording-recovery' })
  }
  resources.connections.set('connection', { peerId: 'peer', disconnect: jest.fn(async () => released()) })
  resources.databases.set('db', {
    connectionHandle: 'connection',
    database: { reserveOrderedRecordingStart: () => handle },
    characteristics: new Map([['ch', characteristicPath()]]),
    descriptors: new Map()
  })
  const startHandle = (
    await current.port.handler(
      { sender: first },
      commandRequest(current, boot, 1, 'gatt.ordered-recording.reserve', { reservationToken: 'reconcile' })
    )
  ).payload.startHandle
  await expectIpcFailure(
    current.port.handler(
      { sender: first },
      commandRequest(current, boot, 2, 'gatt.ordered-recording.start', {
        startHandle,
        databaseHandle: 'db',
        members: [{ memberId: 'A', characteristicHandle: 'ch', deliveryMode: 'prefer-notification' }],
        recording: { id: 'reconcile-recording', maxBytes: 1048576, maxRecords: 100 },
        streamItemCapacity: 8,
        streamByteCapacity: 1024,
        streamReservedControlCapacity: 1
      })
    ),
    { code: 'operation.cancelled' }
  )
  first.startNavigation()
  first.commitNavigation({ processId: 11, routingId: 21 })
  await awaitRendererRetirement(current.binding)
  const successor = createSender('reconcile-client', 'reconcile-window', 'first')
  const next = await bootstrap(current, successor)
  const replacement = current.router.resources.get(String(next.rendererLease.leaseId))
  replacement.connections.set('connection', { peerId: 'peer', disconnect: jest.fn(async () => released()) })
  const receiptStatus = state => ({
    state,
    error: null,
    mappingCommitted: state === 'committed' || state === 'released'
  })
  const reclaim = {
    start: async () => receiptStatus('ready'),
    status: async () => receiptStatus('committed'),
    commit: async () => receiptStatus('committed'),
    cancel: async () => receiptStatus('released'),
    release: async () => receiptStatus('released'),
    retire: async () => undefined
  }
  replacement.databases.set('db', {
    connectionHandle: 'connection',
    database: { reserveOrderedRecordingMarker: () => marker, reserveOrderedRecordingReclaim: () => reclaim },
    characteristics: new Map([['ch', characteristicPath()]]),
    descriptors: new Map()
  })
  expect(
    (
      await current.port.handler(
        { sender: successor },
        commandRequest(current, next, 3, 'gatt.ordered-recording.status', { startHandle })
      )
    ).payload
  ).toMatchObject({ state: 'result', result: receipt })
  await expectIpcFailure(
    current.port.handler(
      { sender: successor },
      commandRequest(current, next, 4, 'gatt.ordered-recording.marker-owner', {
        recordingId: 'reconcile-recording',
        databaseHandle: 'db'
      })
    ),
    { code: 'protocol.malformed' }
  )
  const recoveryToken = (
    await current.port.handler(
      { sender: successor },
      commandRequest(current, next, 5, 'gatt.ordered-recording.recovery', { startHandle })
    )
  ).payload.recoveryToken
  const foreign = createSender('reconcile-client', 'foreign-window', 'replacement')
  const foreignBoot = await bootstrap(current, foreign)
  await expectIpcFailure(
    current.port.handler(
      { sender: foreign },
      commandRequest(current, foreignBoot, 6, 'gatt.ordered-recording.recovery', { startHandle })
    ),
    { code: 'ownership.denied' }
  )
  const reclaimHandle = (
    await current.port.handler(
      { sender: successor },
      commandRequest(current, next, 7, 'gatt.ordered-recording.reclaim.reserve', {
        recoveryToken,
        callerKey: 'transaction',
        databaseHandle: 'db'
      })
    )
  ).payload.reclaimHandle
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 8, 'gatt.ordered-recording.reclaim.start', { reclaimHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 9, 'gatt.ordered-recording.reclaim.commit', { reclaimHandle })
  )
  expect(
    (
      await current.port.handler(
        { sender: successor },
        commandRequest(current, next, 10, 'gatt.ordered-recording.marker-owner', {
          recordingId: 'reconcile-recording',
          databaseHandle: 'db',
          reclaimHandle
        })
      )
    ).payload
  ).toEqual({ startHandle })
  const markerHandle = (
    await current.port.handler(
      { sender: successor },
      commandRequest(current, next, 11, 'gatt.ordered-recording.marker.reserve', {
        startHandle,
        reservationToken: 'marker'
      })
    )
  ).payload.markerHandle
  expect(
    (
      await current.port.handler(
        { sender: successor },
        commandRequest(
          current,
          next,
          12,
          'gatt.ordered-recording.marker.start',
          { startHandle, markerHandle, databaseHandle: 'db', characteristicHandle: 'ch', withResponse: true },
          new Uint8Array([1])
        )
      )
    ).payload.status
  ).toEqual(markerStatus)
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 13, 'gatt.ordered-recording.marker.forget', { startHandle, markerHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 14, 'gatt.ordered-recording.reclaim.release', { reclaimHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 15, 'gatt.ordered-recording.reclaim.retire', { reclaimHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 16, 'gatt.ordered-recording.reclaim.ack-retirement', { reclaimHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 17, 'gatt.ordered-recording.reclaim.forget-retirement', { reclaimHandle })
  )
  await current.port.handler(
    { sender: successor },
    commandRequest(current, next, 18, 'gatt.ordered-recording.reclaim.confirm-forgotten', { reclaimHandle })
  )
  expect(handle.start).toHaveBeenCalledTimes(1)
  await current.binding.destroy()
})

test('authenticated Electron public manager preserves a native terminal-evidence staging failure', async () => {
  const scanStream = createControlledStream()
  const current = createMainFixture({
    scan: jest.fn(async () => ({
      observations: scanStream,
      stop: async () => {
        scanStream.close()
        return released()
      }
    }))
  })
  const sender = createSender('terminal-stage-client', 'terminal-stage-window', 'terminal-stage-session')
  const listeners = []
  const originalSend = sender.send
  sender.send = (channel, event) => {
    originalSend.call(sender, channel, event)
    for (const listener of [...listeners]) listener(event)
  }
  const manager = await createElectronRendererBleManager({
    transport: {
      invoke: request => current.port.handler({ sender }, request),
      subscribe(listener) {
        listeners.push(listener)
        return () => listeners.splice(listeners.indexOf(listener), 1)
      },
      acknowledge: (rendererLease, eventId) =>
        current.port.handler({ sender }, { kind: 'event.ack', rendererLease, eventId })
    }
  })
  const scan = await manager.scan()
  const iterator = scan.observations[Symbol.asyncIterator]()
  const error = markTerminalEvidenceStageFailure({
    code: 'platform.failure',
    domain: 'restoration',
    operation: 'native.scan.terminal-evidence.stage',
    platform: null,
    retryability: 'caller-decides'
  })
  scanStream.push({
    kind: 'terminal',
    reason: 'source-failed',
    droppedItems: 0,
    droppedBytes: 0,
    replacedItems: 0,
    error
  })

  await expect(iterator.next()).resolves.toMatchObject({
    value: { kind: 'terminal', reason: 'source-failed', error }
  })
  expect(sender.sent.some(({ event }) => event.item.terminalEvidenceStageFailed === true)).toBe(true)
  await current.binding.destroy()
})
