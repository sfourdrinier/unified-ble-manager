// __tests__/public-connection-supervisor.test.js

const { createConnectionSupervisor } = require('../src/public/connection-supervisor')
const { BleError } = require('../src/public/errors')
const { EVENT_VOCABULARY } = require('../src/backend-contract/event-vocabulary')
const { IpcConnection } = require('../src/ipc/manager')
const { mapIpcConnectionEvents } = require('../src/ipc/public-manager')
const { broadcastConnectionEvents } = require('../src/public/ble-manager')

function lifecycleEvents() {
  let closed = false
  let resolveNext
  const queue = [
    {
      kind: 'connection-lifecycle',
      previous: 'connecting',
      current: 'connected',
      cause: 'connected',
      connectionGeneration: 'generation-1',
      sequence: 1
    }
  ]
  return {
    [Symbol.asyncIterator]() {
      return {
        next: async () => {
          if (queue.length > 0) return { done: false, value: queue.shift() }
          if (closed) return { done: true, value: undefined }
          return new Promise(resolve => {
            resolveNext = resolve
          })
        },
        return: async () => {
          closed = true
          if (resolveNext !== undefined) resolveNext({ done: true, value: undefined })
          return { done: true, value: undefined }
        },
        [Symbol.asyncIterator]() {
          return this
        }
      }
    }
  }
}

function connection() {
  return {
    peer: { id: 'peer-1', name: null, rssi: null, reference: null, sources: [], lastAdvertisement: null },
    lifecycleEvents: lifecycleEvents(),
    release: jest.fn(async () => ({ state: 'released', failures: [] })),
    disconnect: jest.fn(async () => ({ state: 'released', failures: [] })),
    discover: jest.fn(async () => undefined)
  }
}

function manager(connectionValue) {
  const adapterState = jest.fn(async () => ({
    availability: 'available',
    authorization: 'granted',
    power: 'on',
    backendGeneration: '1',
    updatedAt: 1,
    safeReason: null
  }))
  return {
    adapter: {
      state: adapterState,
      waitUntilReady: jest.fn(async () => adapterState())
    },
    connect: jest.fn(async () => connectionValue),
    capabilities: { supports: () => false },
    peers: { resolve: jest.fn(async () => null) }
  }
}

function wait(milliseconds = 10) {
  return new Promise(resolve => setTimeout(resolve, milliseconds))
}

function deferred() {
  let resolve
  let reject
  const promise = new Promise((resolveValue, rejectValue) => {
    resolve = resolveValue
    reject = rejectValue
  })
  return { promise, resolve, reject }
}

describe('public connection supervisor', () => {
  test('reports a throwing lifecycle iterator factory and releases without configuring', async () => {
    const current = connection()
    const failure = new BleError('stream.closed', 'connection', 'test.events')
    current.lifecycleEvents = {
      [Symbol.asyncIterator]() {
        throw failure
      }
    }
    const configure = jest.fn()
    const supervisor = createConnectionSupervisor(manager(current), 'iterator-factory', {
      configure,
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 }
    })
    supervisor.start()
    for (let tick = 0; tick < 100; tick++) await Promise.resolve()
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
    expect(configure).not.toHaveBeenCalled()
    expect(current.release).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.lastError.code).toBe('stream.closed')
  })

  test.each(['done', 'reject', 'adapter-loss', 'adapter-loss-racing-success'])(
    'settles %s lifecycle during setup and owns late completion',
    async kind => {
      const setup = deferred()
      const event = deferred()
      const first = connection()
      const returned = jest.fn(async () => ({ done: true, value: undefined }))
      first.lifecycleEvents = { [Symbol.asyncIterator]: () => ({ next: () => event.promise, return: returned }) }
      const second = connection()
      const ble = manager(first)
      ble.connect.mockResolvedValueOnce(first).mockResolvedValue(second)
      const configure = jest.fn().mockReturnValueOnce(setup.promise).mockResolvedValue('second')
      const disposeSession = jest.fn(async () => {})
      const supervisor = createConnectionSupervisor(ble, 'setup-observer', {
        configure,
        disposeSession,
        retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 1 }
      })
      supervisor.start()
      for (let tick = 0; tick < 100 && configure.mock.calls.length === 0; tick++) await Promise.resolve()
      if (kind === 'adapter-loss-racing-success') setup.resolve('late')
      if (kind === 'reject') event.reject(new BleError('stream.closed', 'connection', 'test.events'))
      else
        event.resolve(
          kind === 'done'
            ? { done: true }
            : {
                done: false,
                value: {
                  kind: 'connection-lifecycle',
                  previous: 'connected',
                  current: 'lost',
                  cause: 'adapter-loss',
                  connectionGeneration: 'generation-1',
                  sequence: 2
                }
              }
        )
      for (let tick = 0; tick < 100; tick++) await Promise.resolve()
      expect(first.release).toHaveBeenCalledTimes(1)
      expect(returned).toHaveBeenCalledTimes(1)
      if (kind !== 'adapter-loss-racing-success') expect(ble.connect).toHaveBeenCalledTimes(1)
      setup.resolve('late')
      for (let tick = 0; tick < 200; tick++) await Promise.resolve()
      expect(disposeSession).toHaveBeenCalledWith('late')
      if (kind.startsWith('adapter-loss')) {
        expect(ble.adapter.waitUntilReady).toHaveBeenCalledTimes(1)
        expect(ble.connect).toHaveBeenCalledTimes(2)
        expect(supervisor.snapshot.state).toBe('connected')
      } else {
        expect(supervisor.snapshot.state).toBe('stopped')
        expect(supervisor.snapshot.lastError.code).toBe('stream.closed')
      }
      await supervisor.stop()
    }
  )

  test('stop owns and returns the lifecycle iterator acquired during a pending configure', async () => {
    const setup = deferred()
    const current = connection()
    let next
    const returned = jest.fn(async () => {
      next?.({ done: true, value: undefined })
      return { done: true, value: undefined }
    })
    current.lifecycleEvents = {
      [Symbol.asyncIterator]: () => ({
        next: () =>
          new Promise(resolve => {
            next = resolve
          }),
        return: returned
      })
    }
    const configure = jest.fn(() => setup.promise)
    const disposeSession = jest.fn(async () => {})
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'pending-setup-stop', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 },
      configure,
      disposeSession
    })
    supervisor.start()
    for (let tick = 0; tick < 100 && configure.mock.calls.length === 0; tick++) await Promise.resolve()
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'release-failed' })
    expect(returned).toHaveBeenCalledTimes(1)
    expect(current.release).toHaveBeenCalledTimes(1)
    setup.resolve('late-session')
    for (let tick = 0; tick < 100; tick++) await Promise.resolve()
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
    expect(disposeSession).toHaveBeenCalledWith('late-session')
    expect(ble.connect).toHaveBeenCalledTimes(1)
  })

  test.each(['reject', 'resolve'])(
    'observed link loss during configure survives its later %s outcome',
    async outcome => {
      const setup = deferred()
      const first = connection()
      let reader
      const returned = jest.fn(async () => {
        reader?.({ done: true, value: undefined })
        return { done: true, value: undefined }
      })
      first.lifecycleEvents = {
        [Symbol.asyncIterator]: () => ({
          next: () =>
            new Promise(resolve => {
              reader = resolve
            }),
          return: returned
        })
      }
      const second = connection()
      const ble = manager(first)
      ble.connect.mockResolvedValueOnce(first).mockResolvedValue(second)
      const configure = jest.fn().mockReturnValueOnce(setup.promise).mockResolvedValue('second-session')
      const disposeSession = jest.fn(async () => {})
      const supervisor = createConnectionSupervisor(ble, 'setup-loss', {
        retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 2 },
        configure,
        disposeSession
      })
      supervisor.start()
      for (let tick = 0; tick < 100 && configure.mock.calls.length === 0; tick++) await Promise.resolve()
      const lost = {
        sequence: 2,
        previous: 'connected',
        current: 'lost',
        cause: 'peer-link-loss',
        connectionGeneration: 'first-generation'
      }
      reader?.({ done: false, value: lost })
      await Promise.resolve()
      if (outcome === 'reject') setup.reject(new BleError('gatt.stale-handle', 'gatt', 'test.configure'))
      else setup.resolve('first-session')
      for (let tick = 0; tick < 300 && supervisor.snapshot.state !== 'connected'; tick++) await Promise.resolve()
      expect(ble.connect).toHaveBeenCalledTimes(2)
      expect(supervisor.snapshot.state).toBe('connected')
      expect(supervisor.snapshot.lastDisconnect).toMatchObject(lost)
      expect(first.release).toHaveBeenCalledTimes(1)
      expect(returned).toHaveBeenCalledTimes(1)
      if (outcome === 'resolve') expect(disposeSession).toHaveBeenCalledWith('first-session')
      await supervisor.stop()
    }
  )

  // Physical Samsung run (2026-09-18): Bluetooth stayed off longer than the
  // 10 s readiness window; the supervisor parked in `waiting-for-gate` until a
  // manual wake and never reconnected. A readiness wait that times out, or an
  // adapter that is not ready yet, is waited for again (5.0; every host).
  test.each([
    ['a readiness timeout', new BleError('operation.timed-out', 'adapter', 'public-adapter.wait-until-ready')],
    ['an adapter not ready yet', new BleError('adapter.powered-off', 'adapter', 'public-adapter.wait-until-ready')]
  ])('%s keeps waiting for the adapter and reconnects when it returns', async (_name, readinessFailure) => {
    const current = connection()
    const ble = manager(current)
    ble.connect
      .mockRejectedValueOnce(new BleError('adapter.resetting', 'adapter', 'connection.connect'))
      .mockResolvedValue(current)
    ble.adapter.waitUntilReady
      .mockRejectedValueOnce(readinessFailure)
      .mockRejectedValueOnce(readinessFailure)
      .mockImplementation(async () => ble.adapter.state())
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
    })
    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(5)
    expect(supervisor.snapshot.state).toBe('connected')
    expect(ble.adapter.waitUntilReady).toHaveBeenCalledTimes(3)
    expect(ble.connect).toHaveBeenCalledTimes(2)
    await supervisor.stop()
  })

  test('backs off when a false-ready adapter still rejects successor connect as resetting', async () => {
    const loss = deferred()
    const first = connection()
    let lifecycleRead = 0
    first.lifecycleEvents = {
      [Symbol.asyncIterator]: () => ({
        next: async () => {
          lifecycleRead += 1
          if (lifecycleRead === 1) {
            return {
              done: false,
              value: {
                kind: 'connection-lifecycle',
                previous: 'connecting',
                current: 'connected',
                cause: 'connected',
                connectionGeneration: 'generation-1',
                sequence: 1
              }
            }
          }
          return loss.promise
        },
        return: async () => ({ done: true, value: undefined })
      })
    }
    const second = connection()
    const ble = manager(first)
    ble.connect
      .mockResolvedValueOnce(first)
      .mockRejectedValueOnce(new BleError('adapter.resetting', 'adapter', 'direct-gatt.connect'))
      .mockResolvedValueOnce(second)
    const delays = []
    const supervisor = createConnectionSupervisor(ble, 'false-ready-resetting', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      setTimeout: (callback, delayMs) => {
        delays.push(delayMs)
        return globalThis.setTimeout(callback, 0)
      }
    })

    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(1)
    loss.resolve({
      done: false,
      value: {
        kind: 'connection-lifecycle',
        previous: 'connected',
        current: 'lost',
        cause: 'adapter-loss',
        connectionGeneration: 'generation-1',
        sequence: 2
      }
    })
    for (let turn = 0; turn < 200 && ble.connect.mock.calls.length !== 3; turn += 1) await wait(1)

    expect(supervisor.snapshot.state).toBe('connected')
    expect(ble.connect).toHaveBeenCalledTimes(3)
    expect(supervisor.snapshot.attempt).toBe(3)
    expect(delays).toEqual([1, 1])
    await supervisor.stop()
  })

  test('a readiness refusal that waiting cannot fix still waits for a wake', async () => {
    const current = connection()
    const ble = manager(current)
    ble.connect.mockRejectedValueOnce(new BleError('adapter.resetting', 'adapter', 'connection.connect'))
    ble.adapter.waitUntilReady.mockRejectedValue(
      new BleError('permission.denied', 'adapter', 'public-adapter.wait-until-ready')
    )
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
    })
    supervisor.start()
    await wait(50)
    expect(ble.adapter.waitUntilReady).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('waiting-for-gate')
    expect(supervisor.snapshot.lastError.code).toBe('permission.denied')
    await supervisor.stop()
  })

  test('is opt-in and runs one configure callback per connected generation', async () => {
    const current = connection()
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0, maximumAttempts: 1 },
      configure: async () => 'session-1'
    })

    expect(ble.connect).not.toHaveBeenCalled()
    supervisor.start()
    await new Promise(resolve => setTimeout(resolve, 10))

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('connected')
    expect(supervisor.snapshot.session).toBe('session-1')
    await supervisor.stop()
    expect(current.release).toHaveBeenCalledTimes(1)
  })

  test('projects cleanup embedded in supervisor events into an immutable public snapshot', async () => {
    const current = connection()
    const cleanup = {
      state: 'release-failed',
      failures: [
        {
          resourceKind: 'connection',
          error: {
            code: 'platform.failure',
            domain: 'cleanup',
            operation: 'supervisor-event.cleanup',
            platform: {
              domain: 'native',
              code: 'E_CLEANUP',
              safeMessage: 'cleanup failed',
              metadata: { nested: { bytes: new Uint8Array([1, 2, 3]) } }
            },
            retryability: 'caller-decides'
          }
        }
      ]
    }
    current.release.mockResolvedValue(cleanup)
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0, maximumAttempts: 1 }
    })
    const events = supervisor.events[Symbol.asyncIterator]()

    supervisor.start()
    await wait()
    await supervisor.stop()

    let cleanupEvent
    for (let attempt = 0; attempt < 8; attempt += 1) {
      const next = await events.next()
      if (next.done) break
      if (next.value.kind === 'value' && next.value.value.cleanup !== undefined) {
        cleanupEvent = next.value.value
        break
      }
    }
    expect(cleanupEvent).toBeDefined()
    const eventSnapshot = cleanupEvent
    expect(Object.isFrozen(eventSnapshot)).toBe(true)
    const originalAttempt = eventSnapshot.attempt
    expect(Reflect.set(eventSnapshot, 'attempt', originalAttempt + 1)).toBe(false)
    expect(eventSnapshot.attempt).toBe(originalAttempt)
    const projected = cleanupEvent.cleanup
    expect(projected).toMatchObject({ state: 'release-failed' })
    expect(projected).not.toBe(cleanup)
    expect(projected.failures[0].error.platform.metadata.nested.bytes).not.toBe(
      cleanup.failures[0].error.platform.metadata.nested.bytes
    )
    expect(Object.isFrozen(projected)).toBe(true)
    expect(Object.isFrozen(projected.failures[0].error.platform.metadata.nested)).toBe(true)
    cleanup.failures[0].error.platform.metadata.nested.bytes[0] = 9
    expect(projected.failures[0].error.platform.metadata.nested.bytes[0]).toBe(1)
    await events.return()
  })

  test('rejects invalid retry policy before starting work', () => {
    const ble = manager(connection())
    expect(() =>
      createConnectionSupervisor(ble, 'peer-1', {
        retry: { initialDelayMs: -1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
      })
    ).toThrow('argument.invalid')
    expect(ble.connect).not.toHaveBeenCalled()
  })

  test('finalizes ownership after natural retry exhaustion', async () => {
    const ble = manager(null)
    ble.connect.mockRejectedValue(new Error('unavailable'))
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 1 }
    })

    supervisor.start()
    await wait()

    expect(supervisor.snapshot.state).toBe('stopped')
    expect(() =>
      createConnectionSupervisor(ble, 'peer-1', {
        retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 1 }
      })
    ).not.toThrow()
  })

  test('attempts connection release even when lifecycle iterator cleanup fails', async () => {
    const current = connection()
    const iterator = current.lifecycleEvents[Symbol.asyncIterator]()
    iterator.return = jest.fn(async () => {
      throw new Error('iterator cleanup failed')
    })
    current.lifecycleEvents = { [Symbol.asyncIterator]: () => iterator }
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0, maximumAttempts: 1 }
    })

    supervisor.start()
    await wait()
    const cleanup = await supervisor.stop()

    expect(cleanup.state).toBe('release-failed')
    expect(current.release).toHaveBeenCalledTimes(1)
  })

  test('retains a late connection when cancellation cleanup fails', async () => {
    const late = connection()
    late.release.mockRejectedValue(new Error('late release failed'))
    const pending = deferred()
    const ble = manager(late)
    ble.connect.mockReturnValue(pending.promise)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0, maximumAttempts: 1 }
    })

    supervisor.start()
    await wait(1)
    const stopping = supervisor.stop()
    pending.resolve(late)
    const cleanup = await stopping

    expect(cleanup.state).toBe('release-failed')
    expect(late.release).toHaveBeenCalled()
  })

  // Physical run (Samsung, Polar H10): the link dropped while configure was
  // discovering services, and the supervisor stopped. A link loss during
  // setup is a link loss: release, back off and reconnect (owner decision,
  // 5.0). Every host names it `connection.lost`; an adapter loss during
  // setup (`operation.reset`) waits for the adapter, then reconnects. Any
  // other configure failure — including `operation.disconnected`, the app's
  // own release — still stops.
  test.each([
    ['connection.lost', 'connection', 'gatt.discover'],
    ['operation.reset', 'connection', 'gatt.discover']
  ])('a %s during configure reconnects', async (code, domain, operation) => {
    const first = connection()
    const second = connection()
    const ble = manager(first)
    ble.connect.mockResolvedValueOnce(first).mockResolvedValueOnce(second)
    let configureCalls = 0
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      configure: async () => {
        configureCalls += 1
        if (configureCalls === 1) throw new BleError(code, domain, operation)
        return 'session-2'
      }
    })
    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(5)
    expect(supervisor.snapshot.state).toBe('connected')
    expect(ble.connect).toHaveBeenCalledTimes(2)
    expect(configureCalls).toBe(2)
    expect(first.release).toHaveBeenCalledTimes(1)
    expect(first.release.mock.invocationCallOrder[0]).toBeLessThan(ble.connect.mock.invocationCallOrder[1])
    await supervisor.stop()
  })

  test.each([
    ['platform.failure', 'platform'],
    ['gatt.stale-handle', 'gatt'],
    ['operation.disconnected', 'connection'],
    ['platform.security', 'platform']
  ])('a %s configure failure still stops the supervisor', async (code, domain) => {
    const current = connection()
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      configure: async () => {
        throw new BleError(code, domain, 'gatt.discover')
      }
    })
    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'stopped'; turn += 1) await wait(5)
    expect(supervisor.snapshot.state).toBe('stopped')
    expect(supervisor.snapshot.lastError.code).toBe(code)
    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(current.release).toHaveBeenCalledTimes(1)
  })

  test('does not retry after configure cleanup fails', async () => {
    const current = connection()
    current.release.mockResolvedValue({
      state: 'release-failed',
      failures: [
        {
          resourceKind: 'connection',
          error: {
            code: 'platform.failure',
            domain: 'connection',
            operation: 'direct-gatt.connection.disconnect',
            platform: null,
            retryability: 'never'
          }
        }
      ]
    })
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-1', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 3 },
      configure: async () => {
        throw new Error('configure failed')
      }
    })

    supervisor.start()
    await wait()
    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('cleanup-failed')
  })

  test('retries adapter-reset cleanup debt before reconnecting after adapter loss', async () => {
    const loss = deferred()
    const first = connection()
    let lifecycleRead = 0
    first.lifecycleEvents = {
      [Symbol.asyncIterator]: () => ({
        next: async () => {
          lifecycleRead += 1
          if (lifecycleRead === 1) {
            return {
              done: false,
              value: {
                kind: 'connection-lifecycle',
                previous: 'connecting',
                current: 'connected',
                cause: 'connected',
                connectionGeneration: 'generation-1',
                sequence: 1
              }
            }
          }
          return loss.promise
        },
        return: async () => ({ done: true, value: undefined })
      })
    }
    const resetCleanup = {
      state: 'release-failed',
      failures: [
        {
          resourceKind: 'connection',
          error: {
            code: 'operation.reset',
            domain: 'connection',
            operation: 'direct-gatt.connection.disconnect',
            platform: null,
            retryability: 'never'
          }
        }
      ]
    }
    first.release
      .mockResolvedValueOnce(resetCleanup)
      .mockResolvedValueOnce(resetCleanup)
      .mockResolvedValueOnce({ state: 'released', failures: [] })
    const second = connection()
    const ble = manager(first)
    ble.connect.mockResolvedValueOnce(first).mockResolvedValueOnce(second)
    const supervisor = createConnectionSupervisor(ble, 'adapter-reset-cleanup-debt', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 }
    })

    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(1)
    loss.resolve({
      done: false,
      value: {
        kind: 'connection-lifecycle',
        previous: 'connected',
        current: 'lost',
        cause: 'adapter-loss',
        connectionGeneration: 'generation-1',
        sequence: 2
      }
    })

    for (let turn = 0; turn < 200 && ble.connect.mock.calls.length !== 2; turn += 1) await wait(1)

    expect(supervisor.snapshot.state).toBe('connected')
    expect(first.release).toHaveBeenCalledTimes(3)
    expect(ble.adapter.waitUntilReady).toHaveBeenCalledTimes(2)
    expect(ble.connect).toHaveBeenCalledTimes(2)
    expect(first.release.mock.invocationCallOrder[2]).toBeLessThan(ble.connect.mock.invocationCallOrder[1])
    expect(supervisor.snapshot.lastError).toBeNull()
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
    expect(first.release).toHaveBeenCalledTimes(3)
  })

  test.each(['configure throws', 'configure is still pending'])(
    'reconnects when the adapter goes off during setup and its reset interrupts the release: %s',
    async kind => {
      const setup = deferred()
      const loss = deferred()
      const first = connection()
      first.lifecycleEvents = {
        [Symbol.asyncIterator]: () => ({
          next: () => loss.promise,
          return: async () => ({ done: true, value: undefined })
        })
      }
      first.release
        .mockResolvedValueOnce({
          state: 'release-failed',
          failures: [
            {
              resourceKind: 'connection',
              error: {
                code: 'operation.reset',
                domain: 'connection',
                operation: 'direct-gatt.connection.disconnect',
                platform: null,
                retryability: 'never'
              }
            }
          ]
        })
        .mockResolvedValueOnce({ state: 'released', failures: [] })
      const second = connection()
      const ble = manager(first)
      ble.connect.mockResolvedValueOnce(first).mockResolvedValueOnce(second)
      let configured = 0
      const supervisor = createConnectionSupervisor(ble, 'adapter-reset-during-setup', {
        retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 },
        configure: () => {
          configured += 1
          return configured === 1 ? setup.promise : Promise.resolve('session')
        }
      })

      supervisor.start()
      for (let turn = 0; turn < 100 && configured === 0; turn += 1) await wait(1)
      const interrupted = new BleError('operation.reset', 'gatt', 'gatt.discover')
      if (kind === 'configure throws') setup.reject(interrupted)
      else {
        loss.resolve({
          done: false,
          value: {
            kind: 'connection-lifecycle',
            previous: 'connected',
            current: 'lost',
            cause: 'adapter-loss',
            connectionGeneration: 'generation-1',
            sequence: 2
          }
        })
        await wait(5)
        setup.reject(interrupted)
      }
      for (let turn = 0; turn < 200 && ble.connect.mock.calls.length !== 2; turn += 1) await wait(1)
      for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(1)

      expect(supervisor.snapshot.state).toBe('connected')
      expect(first.release).toHaveBeenCalledTimes(2)
      expect(ble.adapter.waitUntilReady).toHaveBeenCalled()
      expect(first.release.mock.invocationCallOrder[1]).toBeLessThan(ble.connect.mock.invocationCallOrder[1])
      await supervisor.stop()
    }
  )

  test('does not reconnect after an adapter-loss cleanup failure that is not an operation reset', async () => {
    const loss = deferred()
    const first = connection()
    let lifecycleRead = 0
    first.lifecycleEvents = {
      [Symbol.asyncIterator]: () => ({
        next: async () => {
          lifecycleRead += 1
          if (lifecycleRead === 1) {
            return {
              done: false,
              value: {
                kind: 'connection-lifecycle',
                previous: 'connecting',
                current: 'connected',
                cause: 'connected',
                connectionGeneration: 'generation-1',
                sequence: 1
              }
            }
          }
          return loss.promise
        },
        return: async () => ({ done: true, value: undefined })
      })
    }
    const cleanupFailure = {
      state: 'release-failed',
      failures: [
        {
          resourceKind: 'connection',
          error: {
            code: 'platform.failure',
            domain: 'connection',
            operation: 'direct-gatt.connection.disconnect',
            platform: null,
            retryability: 'never'
          }
        }
      ]
    }
    first.release.mockResolvedValue(cleanupFailure)
    const ble = manager(first)
    const supervisor = createConnectionSupervisor(ble, 'adapter-loss-non-reset-cleanup', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 }
    })

    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(1)
    loss.resolve({
      done: false,
      value: {
        kind: 'connection-lifecycle',
        previous: 'connected',
        current: 'lost',
        cause: 'adapter-loss',
        connectionGeneration: 'generation-1',
        sequence: 2
      }
    })
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'cleanup-failed'; turn += 1) await wait(1)

    expect(supervisor.snapshot.state).toBe('cleanup-failed')
    expect(ble.connect).toHaveBeenCalledTimes(1)
    await expect(supervisor.stop()).resolves.toMatchObject({
      state: 'release-failed',
      failures: [{ error: { code: 'platform.failure' } }]
    })
  })

  test('retains the first non-retryable adapter-loss cleanup error after final cleanup succeeds', async () => {
    const loss = deferred()
    const first = connection()
    let lifecycleRead = 0
    first.lifecycleEvents = {
      [Symbol.asyncIterator]: () => ({
        next: async () => {
          lifecycleRead += 1
          if (lifecycleRead === 1) {
            return {
              done: false,
              value: {
                kind: 'connection-lifecycle',
                previous: 'connecting',
                current: 'connected',
                cause: 'connected',
                connectionGeneration: 'generation-1',
                sequence: 1
              }
            }
          }
          return loss.promise
        },
        return: async () => ({ done: true, value: undefined })
      })
    }
    const cleanupError = {
      code: 'platform.failure',
      domain: 'connection',
      operation: 'direct-gatt.connection.disconnect',
      platform: {
        domain: 'bluez',
        code: 'org.bluez.Error.Failed',
        safeMessage: 'native release failed',
        metadata: { interface: 'org.bluez.Device1' }
      },
      retryability: 'never'
    }
    const cleanupFailure = {
      state: 'release-failed',
      failures: [
        {
          resourceKind: 'connection',
          error: cleanupError
        }
      ]
    }
    first.release.mockResolvedValueOnce(cleanupFailure).mockResolvedValueOnce({ state: 'released', failures: [] })
    const ble = manager(first)
    const supervisor = createConnectionSupervisor(ble, 'adapter-loss-preserves-cleanup-error', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 }
    })

    supervisor.start()
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(1)
    loss.resolve({
      done: false,
      value: {
        kind: 'connection-lifecycle',
        previous: 'connected',
        current: 'lost',
        cause: 'adapter-loss',
        connectionGeneration: 'generation-1',
        sequence: 2
      }
    })
    for (let turn = 0; turn < 100 && supervisor.snapshot.state !== 'stopped'; turn += 1) await wait(1)

    expect(supervisor.snapshot).toMatchObject({
      state: 'stopped',
      lastError: {
        code: 'platform.failure',
        domain: 'connection',
        operation: 'direct-gatt.connection.disconnect',
        platform: {
          domain: 'bluez',
          code: 'org.bluez.Error.Failed',
          metadata: { interface: 'org.bluez.Device1' }
        }
      }
    })
    expect(first.release).toHaveBeenCalledTimes(2)
    expect(ble.connect).toHaveBeenCalledTimes(1)
  })

  test('releases a connected generation before reconnecting after immediate pause and resume', async () => {
    const first = connection()
    const second = connection()
    const ble = manager(first)
    ble.connect.mockResolvedValueOnce(first).mockResolvedValueOnce(second)
    const supervisor = createConnectionSupervisor(ble, 'peer-pause-resume', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 }
    })

    supervisor.start()
    await wait(5)
    await supervisor.pause('handoff')
    supervisor.resume()
    await wait(5)

    expect(ble.connect).toHaveBeenCalledTimes(2)
    expect(first.release).toHaveBeenCalledTimes(1)
    expect(first.release.mock.invocationCallOrder[0]).toBeLessThan(ble.connect.mock.invocationCallOrder[1])
    await supervisor.stop()
  })

  test('arbitrates a string peer and equivalent referenced peer as one supervisor', () => {
    const ble = manager(connection())
    createConnectionSupervisor(ble, 'peer-equivalent', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
    })
    expect(() =>
      createConnectionSupervisor(
        ble,
        {
          id: 'peer-equivalent',
          name: null,
          rssi: null,
          reference: null,
          sources: [],
          lastAdvertisement: null
        },
        { retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 } }
      )
    ).toThrow('connection.already-owned')

    const bleReference = manager(connection())
    const reference = { version: 1, backendId: 'test', scope: 'system', opaqueId: 'canonical-peer' }
    createConnectionSupervisor(bleReference, reference, {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
    })
    expect(() =>
      createConnectionSupervisor(
        bleReference,
        {
          id: 'display-name',
          name: 'Display name',
          rssi: null,
          reference,
          sources: [],
          lastAdvertisement: null
        },
        { retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 } }
      )
    ).toThrow('connection.already-owned')
  })

  test('waits for a paused configure cleanup before starting a successor generation', async () => {
    const first = connection()
    const second = connection()
    const configurePending = deferred()
    let configureCalls = 0
    const ble = manager(first)
    ble.connect.mockResolvedValueOnce(first).mockResolvedValueOnce(second)
    const supervisor = createConnectionSupervisor(ble, 'peer-configure-generation', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0 },
      configure: () => {
        configureCalls += 1
        return configureCalls === 1 ? configurePending.promise : Promise.resolve('successor-session')
      },
      disposeSession: jest.fn(async () => undefined)
    })

    supervisor.start()
    await wait(1)
    await supervisor.pause('configure-handoff')
    supervisor.resume()
    await wait(5)
    expect(ble.connect).toHaveBeenCalledTimes(1)

    configurePending.resolve('late-session')
    await wait(5)
    expect(ble.connect).toHaveBeenCalledTimes(2)
    await supervisor.stop()
  })

  test('stop settles while adapter state, gate, or configure is pending', async () => {
    const statePending = deferred()
    const stateBle = manager(connection())
    stateBle.adapter.state.mockReturnValue(statePending.promise)
    const stateSupervisor = createConnectionSupervisor(stateBle, 'peer-state', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
    })
    stateSupervisor.start()
    await wait(1)
    await expect(stateSupervisor.stop()).resolves.toMatchObject({ state: 'released' })
    statePending.resolve({
      availability: 'available',
      authorization: 'granted',
      power: 'on',
      backendGeneration: '1',
      updatedAt: 1,
      safeReason: null
    })

    const gatePending = deferred()
    const gateBle = manager(connection())
    const gateSupervisor = createConnectionSupervisor(gateBle, 'peer-gate', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      gate: () => gatePending.promise
    })
    gateSupervisor.start()
    await wait(1)
    await expect(gateSupervisor.stop()).resolves.toMatchObject({ state: 'released' })
    gatePending.resolve('allow')

    const configurePending = deferred()
    const configureConnection = connection()
    const configureBle = manager(configureConnection)
    const configureSupervisor = createConnectionSupervisor(configureBle, 'peer-configure', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      configure: () => configurePending.promise
    })
    configureSupervisor.start()
    await wait(5)
    await expect(configureSupervisor.stop()).resolves.toMatchObject({ state: 'release-failed' })
    configurePending.resolve('late-session')
    await wait(5)
    await expect(configureSupervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test('pausing a pending gate keeps the supervisor resumable after the gate settles', async () => {
    const gatePending = deferred()
    const ble = manager(connection())
    const supervisor = createConnectionSupervisor(ble, 'peer-paused-gate', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      gate: () => gatePending.promise
    })

    supervisor.start()
    await wait(1)
    await supervisor.pause('user-requested')
    supervisor.resume()
    gatePending.resolve('allow')
    await wait(5)
    expect(ble.connect).toHaveBeenCalledTimes(1)
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test('stop settles when pause has deferred a still-pending gate', async () => {
    const gatePending = deferred()
    const ble = manager(connection())
    const supervisor = createConnectionSupervisor(ble, 'peer-paused-stop', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      gate: () => gatePending.promise
    })

    supervisor.start()
    await wait(1)
    await supervisor.pause('stop-requested')
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test('stops after a non-retryable connection error without another attempt', async () => {
    const ble = manager(null)
    ble.connect.mockRejectedValue(new BleError('permission.denied', 'connection', 'test.denied'))
    const supervisor = createConnectionSupervisor(ble, 'peer-denied', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 3 }
    })

    supervisor.start()
    await wait()

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('stopped')
  })

  test('does not reconnect after a stale connection error', async () => {
    const ble = manager(null)
    ble.connect.mockRejectedValue(new BleError('connection.stale', 'connection', 'test.stale'))
    const supervisor = createConnectionSupervisor(ble, 'peer-stale', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 3 }
    })

    supervisor.start()
    await wait()

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('stopped')
  })

  test('does not retry a connection.failed carrying never (terminal refusal)', async () => {
    const ble = manager(null)
    ble.connect.mockRejectedValue(
      new BleError('connection.failed', 'connection', 'test.security-refused', { retryability: 'never' })
    )
    const supervisor = createConnectionSupervisor(ble, 'peer-terminal', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 5 }
    })

    supervisor.start()
    await wait()

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('stopped')
    expect(supervisor.snapshot.lastError).toMatchObject({ code: 'connection.failed', retryability: 'never' })
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test('retries a connection.failed carrying caller-decides with backoff', async () => {
    const ble = manager(null)
    ble.connect.mockRejectedValue(
      new BleError('connection.failed', 'connection', 'test.transient', { retryability: 'caller-decides' })
    )
    const supervisor = createConnectionSupervisor(ble, 'peer-transient', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 3 }
    })

    supervisor.start()
    for (let turn = 0; turn < 100 && ble.connect.mock.calls.length < 3; turn += 1) await wait(5)

    expect(ble.connect).toHaveBeenCalledTimes(3)
    expect(supervisor.snapshot.state).toBe('stopped')
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test('does not start another attempt after a backoff exhausts the elapsed retry budget', async () => {
    let now = 0
    const ble = manager(null)
    ble.connect.mockRejectedValue(new BleError('connection.failed', 'connection', 'test.elapsed'))
    const supervisor = createConnectionSupervisor(ble, 'peer-elapsed', {
      retry: { initialDelayMs: 1_000, maximumDelayMs: 1_000, multiplier: 1, jitter: 0, maximumElapsedMs: 100 },
      now: () => now,
      setTimeout: callback => {
        now = 200
        callback()
        return 1
      },
      clearTimeout: () => undefined
    })

    supervisor.start()
    await wait()

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('stopped')
  })

  test('records a rejected asynchronous gate without an unhandled run rejection', async () => {
    const supervisor = createConnectionSupervisor(manager(connection()), 'peer-gate-rejection', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      gate: async () => {
        throw new Error('gate failed')
      }
    })

    supervisor.start()
    await wait()

    expect(supervisor.snapshot.state).toBe('stopped')
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  test.each([
    [new Error('configuration failed'), 'connection.failed', 'connection-supervisor.attempt'],
    [
      new BleError('operation.aborted', 'gatt', 'live-dashboard.pmd.configure'),
      'operation.aborted',
      'live-dashboard.pmd.configure'
    ]
  ])('does not reconnect and preserves typed configure failure %s', async (failure, code, operation) => {
    const current = connection()
    const ble = manager(current)
    const supervisor = createConnectionSupervisor(ble, 'peer-configure-failure', {
      retry: { initialDelayMs: 0, maximumDelayMs: 0, multiplier: 1, jitter: 0, maximumAttempts: 3 },
      configure: async () => {
        throw failure
      }
    })

    supervisor.start()
    await wait()

    expect(ble.connect).toHaveBeenCalledTimes(1)
    expect(supervisor.snapshot.state).toBe('stopped')
    expect(supervisor.snapshot.lastError).toMatchObject({ code, operation })
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
  })

  // Finding F4: one vocabulary, same behaviour on every platform. The event
  // table says an app-requested disconnect reconnects; the supervisor must
  // make that decision whether the link beneath it is a reference-host
  // connection or an IPC (Electron/Tauri) connection whose renderer
  // delivered the release through the shared projection.
  test.each([['reference host'], ['IPC (Electron/Tauri)']])(
    'an app-requested disconnect reconnects on %s, per the event vocabulary',
    async host => {
      const entry = EVENT_VOCABULARY.find(row => row.event === 'requested-disconnect')
      expect(entry.supervisor).toMatchObject({ context: 'lifecycle', decision: 'reconnect' })
      expect(entry.names.lifecycle).toMatchObject({ current: 'disconnected', cause: 'requested-disconnect' })
      const releasedEvent = {
        kind: 'connection-lifecycle',
        previous: 'connected',
        current: entry.names.lifecycle.current,
        cause: entry.names.lifecycle.cause,
        connectionGeneration: 'generation-1',
        sequence: 2
      }

      let releaseAppLink
      let first
      if (host === 'IPC (Electron/Tauri)') {
        const queued = []
        const waiters = []
        let closed = false
        const settle = () => {
          while (waiters.length > 0 && (queued.length > 0 || closed)) {
            const waiter = waiters.shift()
            if (queued.length > 0) waiter.resolve({ done: false, value: queued.shift() })
            else waiter.resolve({ done: true, value: undefined })
          }
        }
        const hostEvents = {
          [Symbol.asyncIterator]() {
            return {
              next() {
                if (queued.length > 0) return Promise.resolve({ done: false, value: queued.shift() })
                if (closed) return Promise.resolve({ done: true, value: undefined })
                return new Promise(resolve => waiters.push({ resolve }))
              },
              return: async () => {
                closed = true
                settle()
                return { done: true, value: undefined }
              }
            }
          }
        }
        const subscription = {
          events: hostEvents,
          unsubscribe: async () => {
            closed = true
            settle()
            return { state: 'released', failures: [] }
          }
        }
        const ipcManager = {
          bootstrap: { attachment: { attachmentId: 'attachment-1' } },
          subscribeConnectionEvents: async () => subscription,
          route: async command => {
            if (command === 'connection.disconnect') return { state: 'released', failures: [] }
            throw new Error(`unexpected route ${command}`)
          },
          retryUnresolvedAdmissionCleanup: async () => []
        }
        const base = new IpcConnection(ipcManager, 'handle-1', 'peer-1', 'connection-1', 'lease-1', 'generation-1')
        const identity = {
          attachmentId: 'attachment-1',
          peerId: 'peer-1',
          connectionId: 'connection-1',
          ownerLeaseId: 'lease-1',
          connectionGeneration: 'generation-1'
        }
        first = {
          peer: { id: 'peer-1', name: null, rssi: null, reference: null, sources: [], lastAdvertisement: null },
          lifecycleEvents: broadcastConnectionEvents(mapIpcConnectionEvents(base.events, identity)),
          release: jest.fn(async () => base.release()),
          disconnect: jest.fn(async () => base.disconnect()),
          discover: jest.fn(async () => undefined)
        }
        releaseAppLink = () => base.disconnect()
      } else {
        const queue = [
          {
            kind: 'connection-lifecycle',
            previous: 'connecting',
            current: 'connected',
            cause: 'connected',
            connectionGeneration: 'generation-1',
            sequence: 1
          }
        ]
        let closed = false
        let resolveNext
        const pushable = {
          [Symbol.asyncIterator]() {
            return {
              next: async () => {
                if (queue.length > 0) return { done: false, value: queue.shift() }
                if (closed) return { done: true, value: undefined }
                return new Promise(resolve => {
                  resolveNext = resolve
                })
              },
              return: async () => {
                closed = true
                if (resolveNext !== undefined) resolveNext({ done: true, value: undefined })
                return { done: true, value: undefined }
              },
              [Symbol.asyncIterator]() {
                return this
              }
            }
          },
          push(value) {
            queue.push(value)
            if (resolveNext !== undefined) {
              const resolve = resolveNext
              resolveNext = undefined
              resolve({ done: false, value: queue.shift() })
            }
          },
          closeBare() {
            closed = true
            if (resolveNext !== undefined) {
              const resolve = resolveNext
              resolveNext = undefined
              resolve({ done: true, value: undefined })
            }
          }
        }
        first = connection()
        first.lifecycleEvents = pushable
        releaseAppLink = async () => {
          pushable.push({ ...releasedEvent })
          pushable.closeBare()
        }
      }

      const second = connection()
      const ble = manager(first)
      ble.connect.mockResolvedValueOnce(first).mockResolvedValue(second)
      const supervisor = createConnectionSupervisor(ble, 'peer-1', {
        retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 }
      })
      supervisor.start()
      for (let turn = 0; turn < 200 && supervisor.snapshot.state !== 'connected'; turn += 1) await wait(5)
      expect(supervisor.snapshot.state).toBe('connected')
      expect(ble.connect).toHaveBeenCalledTimes(1)

      await releaseAppLink()
      for (let turn = 0; turn < 400 && ble.connect.mock.calls.length < 2; turn += 1) await wait(5)
      expect(ble.connect).toHaveBeenCalledTimes(2)
      expect(first.release).toHaveBeenCalled()
      await supervisor.stop()
    }
  )

  test('retains a late configure-session disposal failure after stop finalized', async () => {
    const configurePending = deferred()
    const connectionValue = connection()
    let disposalAttempts = 0
    const supervisor = createConnectionSupervisor(manager(connectionValue), 'peer-late-session', {
      retry: { initialDelayMs: 1, maximumDelayMs: 1, multiplier: 1, jitter: 0 },
      configure: () => configurePending.promise,
      disposeSession: async () => {
        disposalAttempts += 1
        if (disposalAttempts === 1) throw new Error('late session disposal failed')
      }
    })
    supervisor.start()
    await wait(5)
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'release-failed' })
    configurePending.resolve('late-session')
    await wait(5)
    expect(supervisor.snapshot.state).toBe('cleanup-failed')
    expect(supervisor.snapshot.lastError).toMatchObject({ code: 'connection.failed' })
    expect(connectionValue.release).toHaveBeenCalled()
    await expect(supervisor.stop()).resolves.toMatchObject({ state: 'released' })
    expect(disposalAttempts).toBe(2)
  })
})
