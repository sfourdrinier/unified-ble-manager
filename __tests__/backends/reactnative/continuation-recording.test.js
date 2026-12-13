// __tests__/backends/reactnative/continuation-recording.test.js
const {
  parseContinuationRecordingBatch,
  parseContinuationRecordingRecords,
  createContinuationRecordingController,
  createNativeContinuationRecordingController
} = require('../../../src/core/continuation-recording')

const selector = {
  serviceUuid: '0000180d-0000-1000-8000-00805f9b34fb',
  serviceOccurrence: 1,
  characteristicUuid: '00002a37-0000-1000-8000-00805f9b34fb',
  characteristicOccurrence: 1
}
const metadata = () => ({
  session: {
    peerId: 'peer',
    sessionId: '1',
    backendInstanceId: 'backend',
    sessionStartedAtUnixNs: '123',
    sessionEpoch: 'backend:1:123'
  },
  consumer: {
    consumer: 'ubm-continuation-0',
    peerId: 'peer',
    connectionGeneration: '1',
    databaseGeneration: '2',
    selector: { ...selector }
  }
})
const entry = ordinal => ({
  ordinal,
  metadata: metadata(),
  record: { t: 'value', consumer: 'ubm-continuation-0', valueB64: 'AEg=', delivery: 'notification' }
})
const size = records => records.reduce((total, record) => total + Buffer.byteLength(JSON.stringify(record)), 0)
const batch = () => {
  const records = [entry(4), entry(5)]
  return { token: 'h10:1', bytes: size(records), more: false, records }
}

test('canonical offline row-array decoding needs no fabricated prepare token and preserves raw byte accounting', () => {
  const input = batch()
  const rows = parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })
  expect(rows.bytes).toBe(input.bytes)
  expect(rows.records).toEqual(parseContinuationRecordingBatch(input, { maxItems: 20, maxBytes: 2000 }).records)
  expect(rows).not.toHaveProperty('token')
  expect(input.records[0].record.valueB64).toBe('AEg=')
  expect(() => parseContinuationRecordingRecords(input.records, { maxItems: 1, maxBytes: 2000 })).toThrow()
  expect(() => parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: input.bytes - 1 })).toThrow()
  input.records[0].record.valueB64 = '?'
  expect(() => parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })).toThrow()
})

test('canonical offline row-array decoding preserves a valid native notification receipt', () => {
  const input = batch()
  input.records[0].record.receipt = {
    receivedAtUtcMs: -0.5,
    receivedAtMonotonicMs: 42.25,
    clockId: 'native-receipt-clock',
    origin: 'native'
  }
  input.bytes = size(input.records)
  const result = parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })
  expect(result.records[0].record.receipt).toEqual(input.records[0].record.receipt)
})

test('canonical offline row-array decoding rejects an invalid native notification receipt', () => {
  const input = batch()
  input.records[0].record.receipt = {
    receivedAtUtcMs: 1,
    receivedAtMonotonicMs: -1,
    clockId: 'native-receipt-clock',
    origin: 'native'
  }
  expect(() => parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })).toThrow()
})

test('durable batches expose owned bytes and historical generation metadata without acknowledging', () => {
  const input = batch()
  const result = parseContinuationRecordingBatch(input, { maxItems: 20, maxBytes: 2000 })
  expect(result.records[0].record.value).toEqual(new Uint8Array([0, 72]))
  expect(result.records[0].record.valueB64).toBeUndefined()
  input.records[0].metadata.consumer.selector.serviceOccurrence = 9
  expect(result.records[0].metadata.consumer.selector.serviceOccurrence).toBe(1)
  expect(result.records[0].metadata.session.sessionEpoch).toBe('backend:1:123')
  expect(result.token).toBe('h10:1')
})

test('registration and control records retain one shared cursor and explicit nullable consumer metadata', () => {
  const value = batch()
  value.records[0].record = { t: 'consumer-registration', consumer: 'ubm-continuation-0' }
  value.records[1].metadata.consumer = null
  value.records[1].record = { t: 'ingress-drop', class: 'control', count: 1 }
  value.bytes = size(value.records)
  expect(parseContinuationRecordingBatch(value, { maxItems: 20, maxBytes: 2000 }).records).toHaveLength(2)
  expect(
    parseContinuationRecordingBatch(
      { token: null, records: [], bytes: 0, more: false },
      { maxItems: 20, maxBytes: 2000 }
    ).token
  ).toBeNull()
})

test('peer-scoped lifecycle replay accepts its peer and refuses foreign evidence without consuming it', async () => {
  const input = batch()
  input.records = [input.records[0]]
  input.records[0].metadata.consumer = null
  input.records[0].record = {
    t: 'link',
    peerId: 'peer',
    connectionGeneration: '1',
    databaseGeneration: '2',
    reason: 'peer'
  }
  input.bytes = size(input.records)
  const access = { prepare: jest.fn(async () => input), acknowledge: jest.fn(), clear: jest.fn() }
  const controller = createContinuationRecordingController(access)
  expect((await controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).records[0].record.peerId).toBe('peer')
  input.records[0].record.peerId = 'foreign-peer'
  input.bytes = size(input.records)
  await expect(controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
    code: 'protocol.malformed'
  })
  expect(access.acknowledge).not.toHaveBeenCalled()
  expect(access.clear).not.toHaveBeenCalled()
  expect(input.records[0].record.peerId).toBe('foreign-peer')
})

test('rejects falsely reported serialized sizes and accounts UTF-8 metadata before returning data', () => {
  const value = batch()
  expect(() => parseContinuationRecordingBatch({ ...value, bytes: 0 }, { maxItems: 20, maxBytes: 2000 })).toThrow()
  value.records[0].metadata.session.sessionEpoch = 'é'.repeat(100)
  value.bytes = size(value.records)
  expect(parseContinuationRecordingBatch(value, { maxItems: 20, maxBytes: 2000 }).bytes).toBe(value.bytes)
  expect(() =>
    parseContinuationRecordingBatch({ ...value, bytes: 1 }, { maxItems: 20, maxBytes: value.bytes - 1 })
  ).toThrow()
})

test.each(['gap', 'consumer', 'peer', 'base64', 'null-metadata', 'unknown', 'token', 'bounds'])(
  'refuses malformed durable batch (%s)',
  mutation => {
    const value = batch()
    if (mutation === 'gap') value.records[1].ordinal = 7
    if (mutation === 'consumer') value.records[0].record.consumer = 'another'
    if (mutation === 'peer') value.records[0].metadata.consumer.peerId = 'another'
    if (mutation === 'base64') value.records[0].record.valueB64 = '?'
    if (mutation === 'null-metadata') value.records[0].metadata.consumer = null
    if (mutation === 'unknown') value.records[0].record.ignored = true
    if (mutation === 'token') value.token = null
    if (mutation === 'bounds') value.bytes = 2001
    expect(() => parseContinuationRecordingBatch(value, { maxItems: 20, maxBytes: 2000 })).toThrow()
  }
)

test('recording prepare never acknowledges, releases, or silently deletes; bounds validate before dispatch', async () => {
  const access = {
    prepare: jest.fn(async () => batch()),
    acknowledge: jest.fn(async (id, token) => ({ token, acknowledged: true, records: 2 })),
    clear: jest.fn(async () => ({ cleared: true, records: 2 }))
  }
  const controller = createContinuationRecordingController(access)
  const prepared = await controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })
  expect(access.acknowledge).not.toHaveBeenCalled()
  expect(access.clear).not.toHaveBeenCalled()
  expect(await controller.acknowledge('h10', prepared.token)).toEqual({
    token: 'h10:1',
    acknowledged: true,
    records: 2
  })
  for (const options of [
    { maxItems: 2049, maxBytes: 2000 },
    { maxItems: 2, maxBytes: 4194305 },
    { maxItems: 0, maxBytes: 1 }
  ]) {
    await expect(controller.prepare('h10', options)).rejects.toMatchObject({ code: 'argument.invalid' })
  }
  await expect(controller.prepare('../escape', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
    code: 'argument.invalid'
  })
  expect(access.prepare).toHaveBeenCalledTimes(1)
  access.acknowledge.mockResolvedValue({ token: 'another', acknowledged: true, records: 2 })
  await expect(controller.acknowledge('h10', 'h10:1')).rejects.toMatchObject({ code: 'protocol.malformed' })
})

test('status distinguishes persisted collection failure from retryable local diagnostic history', async () => {
  const diagnostic = {
    kind: 'storage.io',
    detail: 'writer busy',
    operation: 'append',
    sqliteExtendedCode: 5,
    sqliteCode: 'DatabaseBusy'
  }
  const snapshot = {
    recordingId: 'h10',
    phase: 'recording',
    accepting: true,
    records: 2,
    bytes: 700,
    lostRecords: 0,
    maxBytes: 1048576,
    maxRecords: 100,
    encrypted: false,
    runtimeFailure: { ...diagnostic, persisted: false },
    collectionFailure: null
  }
  const access = {
    status: jest.fn(async () => snapshot),
    stop: jest.fn(async () => ({ ...snapshot, phase: 'stopped', accepting: false, radioRelease: 'not-requested' }))
  }
  const controller = createContinuationRecordingController(access)
  expect((await controller.status('h10')).accepting).toBe(true)
  expect((await controller.stop('h10')).phase).toBe('stopped')
  access.status.mockResolvedValue({
    ...snapshot,
    accepting: false,
    collectionFailure: { ...diagnostic, persisted: false, persistenceFailure: diagnostic }
  })
  expect((await controller.status('h10')).collectionFailure.persistenceFailure.sqliteExtendedCode).toBe(5)
  expect((await controller.status('h10')).collectionFailure).not.toHaveProperty('knownRecordedLoss')
  access.status.mockResolvedValue({
    ...snapshot,
    accepting: false,
    collectionFailure: { ...diagnostic, persisted: true, knownRecordedLoss: { items: 2, bytes: 7 } }
  })
  expect((await controller.status('h10')).collectionFailure.knownRecordedLoss).toEqual({ items: 2, bytes: 7 })
  access.status.mockResolvedValue({
    ...snapshot,
    accepting: false,
    collectionFailure: { ...diagnostic, persisted: true, knownRecordedLoss: { items: 2 } }
  })
  expect((await controller.status('h10')).collectionFailure.knownRecordedLoss).toEqual({ items: 2 })
  access.status.mockResolvedValue({ ...snapshot, collectionFailure: { ...diagnostic, persisted: true } })
  await expect(controller.status('h10')).rejects.toMatchObject({ code: 'protocol.malformed' })
  access.status.mockResolvedValue({ ...snapshot, recordingId: 'other' })
  await expect(controller.status('h10')).rejects.toMatchObject({ code: 'protocol.malformed' })
  access.stop.mockResolvedValue(snapshot)
  await expect(controller.stop('h10')).rejects.toMatchObject({ code: 'protocol.malformed' })
})

test('native recording control preserves receiver and decodes envelopes without opening a radio', async () => {
  class Store {
    id = 'h10'
    async prepare(id) {
      expect(id).toBe(this.id)
      return JSON.stringify({ ok: true, value: batch() })
    }
  }
  const store = new Store()
  const controller = createNativeContinuationRecordingController(store, 'ubm-desktop')
  expect((await controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).records).toHaveLength(2)
  store.prepare = async () =>
    JSON.stringify({
      ok: false,
      error: { code: 'platform.failure', domain: 'platform', operation: 'continuation.recording', detail: 'disk full' },
      commit: null,
      retryability: 'never'
    })
  await expect(controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
    code: 'platform.failure',
    operation: 'continuation.recording'
  })
})

test('native recording prepare accepts a valid retained prefix larger than the ordinary wire envelope and never auto-acks', async () => {
  const records = Array.from({ length: 1600 }, (_, index) => {
    const record = entry(index + 1)
    record.record.valueB64 = Buffer.alloc(240, 72).toString('base64')
    return record
  })
  const held = { token: 'h10:oversized-prefix', records, bytes: size(records), more: true }
  const text = JSON.stringify({ ok: true, value: held })
  expect(Buffer.byteLength(text)).toBeGreaterThan(1048576)
  const { parseInvokeEnvelope } = require('../../../src/backends/reactnative/rust-core-wire')
  expect(parseInvokeEnvelope(text, 'counters.describe').error.normalized.code).toBe('bytes.too-large')
  const access = { prepare: jest.fn(async () => text), acknowledge: jest.fn() }
  const controller = createNativeContinuationRecordingController(access, 'android')
  const first = await controller.prepare('h10', { maxItems: 2048, maxBytes: 4194304 })
  const replay = await controller.prepare('h10', { maxItems: 2048, maxBytes: 4194304 })
  expect(first.token).toBe(held.token)
  expect(replay).toEqual(first)
  expect(first.records).toHaveLength(1600)
  expect(access.acknowledge).not.toHaveBeenCalled()
})

const nativeBatchText = (rows, declaredBytes = rows.reduce((count, row) => count + Buffer.byteLength(row), 0)) =>
  `{"ok":true,"value":{"token":"h10:raw","records":[${rows.join(',')}],"bytes":${declaredBytes},"more":false}}`

test('native recording prepare validates original fractional and integer float lexemes without retiming receipts', async () => {
  const input = entry(1)
  input.metadata.session.backendInstanceId = '路線 \"value\": [not a field]'
  input.record.receipt = { receivedAtUtcMs: -0.5, receivedAtMonotonicMs: 42, clockId: 'native', origin: 'native' }
  const row = JSON.stringify(input).replace('"receivedAtMonotonicMs":42', '"receivedAtMonotonicMs":42.0')
  const bytes = Buffer.byteLength(row)
  expect(bytes).not.toBe(Buffer.byteLength(JSON.stringify(JSON.parse(row))))
  const controller = createNativeContinuationRecordingController(
    { prepare: async () => nativeBatchText([row]) },
    'android'
  )
  const result = await controller.prepare('h10', { maxItems: 20, maxBytes: bytes })
  expect(result.bytes).toBe(bytes)
  expect(result.records[0].record.receipt).toEqual(input.record.receipt)
  expect(result.records[0].metadata.session.backendInstanceId).toBe(input.metadata.session.backendInstanceId)
})

test('native recording prepare rejects false byte totals and ambiguous duplicate fields', async () => {
  const row = JSON.stringify(entry(1))
  const bytes = Buffer.byteLength(row)
  for (const text of [
    nativeBatchText([row], bytes - 1),
    nativeBatchText([row], bytes + 1),
    nativeBatchText([row]).replace('"records":[', '"records":[],"records":['),
    nativeBatchText([row]).replace('"value":{', '"value":{},"value":{')
  ]) {
    const controller = createNativeContinuationRecordingController({ prepare: async () => text }, 'android')
    await expect(controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
      code: 'protocol.malformed'
    })
  }
})

test('retained receipt decoding snapshots inputs and rejects receipts on control records', () => {
  const input = batch()
  input.records[0].record.receipt = {
    receivedAtUtcMs: -0.5,
    receivedAtMonotonicMs: 42.25,
    clockId: 'native',
    origin: 'native'
  }
  const result = parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })
  input.records[0].record.receipt.receivedAtUtcMs = 999
  expect(result.records[0].record.receipt.receivedAtUtcMs).toBe(-0.5)
  expect(Object.isFrozen(result.records[0].record.receipt)).toBe(true)
  input.records[0].record = { t: 'ingress-drop', class: 'control', count: 1, receipt: input.records[0].record.receipt }
  expect(() => parseContinuationRecordingRecords(input.records, { maxItems: 20, maxBytes: 2000 })).toThrow()
})

test.each(['status', 'prepare'])('native recording %s retains its own bounded operation error', async operation => {
  const controller = createNativeContinuationRecordingController(
    { [operation]: async () => ' '.repeat(5 * 1024 * 1024) },
    'android'
  )
  const pending =
    operation === 'prepare'
      ? controller.prepare('h10', { maxItems: 2048, maxBytes: 4194304 })
      : controller.status('h10')
  await expect(pending).rejects.toMatchObject({
    code: 'bytes.too-large',
    operation: `react-native-rust-core.wire.continuation.recording.${operation}.envelope`
  })
})

test('larger prepare allowance does not permit malformed envelope fields or non-null write commitment', async () => {
  const access = { prepare: jest.fn(async () => JSON.stringify({ ok: true, value: batch(), ignored: true })) }
  const controller = createNativeContinuationRecordingController(access, 'android')
  await expect(controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
    code: 'protocol.malformed'
  })
  access.prepare.mockResolvedValue(
    JSON.stringify({
      ok: false,
      error: {
        code: 'platform.failure',
        domain: 'platform',
        operation: 'continuation.recording.prepare',
        detail: null
      },
      commit: 'confirmed',
      retryability: 'never'
    })
  )
  await expect(controller.prepare('h10', { maxItems: 20, maxBytes: 2000 })).rejects.toMatchObject({
    code: 'protocol.malformed'
  })
})

test('recording status preserves ordinary shape and validates versioned ordered lifecycle', async () => {
  const snapshot = {
    recordingId: 'h10',
    phase: 'recording',
    accepting: true,
    records: 0,
    bytes: 0,
    lostRecords: 0,
    maxBytes: 1048576,
    maxRecords: 100,
    encrypted: false,
    runtimeFailure: null,
    collectionFailure: null
  }
  const access = { status: jest.fn(async () => snapshot) }
  const controller = createContinuationRecordingController(access)
  expect(await controller.status('h10')).not.toHaveProperty('orderedOwner')
  const owner = {
    version: 1,
    producerIncarnation: 'producer',
    collectionId: '18446744073709551615',
    sourceGeneration: { kind: 'counter', value: '18446744073709551615' },
    state: 'live',
    uncertainTail: null
  }
  access.status.mockResolvedValue({ ...snapshot, orderedOwner: owner })
  expect((await controller.status('h10')).orderedOwner).toEqual(owner)
  access.status.mockResolvedValue({
    ...snapshot,
    phase: 'stopped',
    accepting: false,
    orderedOwner: { ...owner, sourceGeneration: null, state: 'interrupted', uncertainTail: true }
  })
  expect((await controller.status('h10')).orderedOwner).toMatchObject({ state: 'interrupted', uncertainTail: true })
  for (const invalid of [
    { ...owner, version: 2 },
    { ...owner, collectionId: '18446744073709551616' },
    { ...owner, sourceGeneration: { kind: 'counter', value: '01' } },
    { ...owner, state: 'interrupted', uncertainTail: null },
    { ...owner, extra: true }
  ]) {
    access.status.mockResolvedValue({ ...snapshot, orderedOwner: invalid })
    await expect(controller.status('h10')).rejects.toMatchObject({ code: 'protocol.malformed' })
  }
})

test('ordered prepare validates versioned rows and shares the explicit reader cursor', async () => {
  const metadata = {
    kind: 'ordered',
    version: 1,
    recordingId: 'h10',
    peerId: 'peer',
    collectionId: '4',
    sourceGeneration: { kind: 'opaque', value: 'source' },
    deliveryId: '1'
  }
  const value = {
    kind: 'value',
    ordinal: '18446744073709551615',
    member: '1',
    membership: { member: '3', epoch: '8' },
    bytes: [0, 255],
    delivery: 'notification',
    provenance: 'read-or-notification'
  }
  const terminal = {
    kind: 'terminal',
    reason: { kind: 'source-overflow' },
    tailUncertain: true,
    rejectedValues: null,
    rejectedLoss: { scope: { kind: 'unknown' }, unit: 'source-records', count: null, bytes: null },
    sourceRejection: { kind: 'marker', markerId: '18446744073709551615' },
    sourceFailureMember: null,
    secondaryFailure: null,
    additionalFailureCount: '0'
  }
  const rows = [
    { ordinal: 5, metadata, record: value },
    {
      ordinal: 6,
      metadata: { ...metadata, deliveryId: '2' },
      record: { kind: 'marker', markerId: '5', ordinal: '18446744073709551615' }
    },
    { ordinal: 7, metadata: { ...metadata, deliveryId: '3' }, record: terminal }
  ]
  const input = { token: 'h10:1', records: rows, bytes: size(rows), more: false }
  const access = {
    prepare: jest.fn(async () => input),
    acknowledge: jest.fn(async (id, token) => ({ token, acknowledged: true, records: 3 }))
  }
  const controller = createContinuationRecordingController(access)
  const batch = await controller.prepareOrdered('h10', { maxItems: 10, maxBytes: 4096 })
  expect(batch.records.map(row => row.record.kind)).toEqual(['value', 'marker', 'terminal'])
  expect(batch.records[0].record.bytes).toEqual(new Uint8Array([0, 255]))
  expect(batch.records[0].record.membership.epoch).toBe('8')
  expect(batch.records[2].record.sourceRejection.markerId).toBe('18446744073709551615')
  expect(access.acknowledge).not.toHaveBeenCalled()
  rows[0].record.bytes[0] = 7
  expect(batch.records[0].record.bytes[0]).toBe(0)
  rows[0].record.bytes[0] = 0
  await expect(controller.prepare('h10', { maxItems: 10, maxBytes: 4096 })).rejects.toMatchObject({
    code: 'protocol.malformed'
  })
  await controller.acknowledge('h10', batch.token)
  expect(access.acknowledge).toHaveBeenCalledWith('h10', 'h10:1')
  for (const badMetadata of [
    { ...metadata, version: 4 },
    { ...metadata, recordingId: 'other' },
    { ...metadata, deliveryId: null }
  ]) {
    const record = { ordinal: 5, metadata: badMetadata, record: value }
    access.prepare.mockResolvedValue({ token: 'h10:2', records: [record], bytes: size([record]), more: false })
    await expect(controller.prepareOrdered('h10', { maxItems: 10, maxBytes: 4096 })).rejects.toMatchObject({
      code: 'protocol.malformed'
    })
  }
})

test('ordered prepare preserves no-source setup failure evidence without a fabricated generation', async () => {
  const failure = {
    code: 'platform.failure',
    domain: 'gatt',
    operation: 'subscribe',
    detail: '',
    platformDomain: null,
    platformCode: null,
    platformMessage: null,
    platformMetadata: { attempt: { kind: 'int', value: '-9223372036854775808' }, message: { kind: 'text', value: '' } }
  }
  const row = {
    ordinal: 1,
    metadata: {
      kind: 'ordered',
      version: 1,
      recordingId: 'h10',
      peerId: 'peer',
      collectionId: '1',
      sourceGeneration: null,
      deliveryId: null
    },
    record: {
      kind: 'setup-terminal',
      sourceCreated: false,
      tailUncertain: false,
      failure,
      setupFailure: null,
      fenceFailure: null,
      members: [
        { member: '1', acquisition: 'not-started', delivery: 'unknown', cleanupReleased: true, cleanupError: null }
      ]
    }
  }
  const controller = createContinuationRecordingController({
    prepare: async () => ({ token: 'h10:1', records: [row], bytes: size([row]), more: false })
  })
  const result = await controller.prepareOrdered('h10', { maxItems: 10, maxBytes: 4096 })
  expect(result.records[0].metadata.sourceGeneration).toBeNull()
  expect(result.records[0].record.failure).toEqual(failure)
  expect(result.records[0].record.members[0].acquisition).toBe('not-started')
})

test('native ordered v3 replay keeps the original receipt and serialized float size across prepares', async () => {
  const receipt = { receivedAtUtcMs: -0.5, receivedAtMonotonicMs: 42, clockId: 'native-é', origin: 'native' }
  const row = {
    ordinal: 1,
    metadata: {
      kind: 'ordered',
      version: 3,
      recordingId: 'h10',
      peerId: 'peer',
      collectionId: '1',
      sourceGeneration: { kind: 'counter', value: '4' },
      deliveryId: '1'
    },
    record: {
      kind: 'value',
      ordinal: '18446744073709551615',
      member: '0',
      membership: { member: '4', epoch: '3' },
      bytes: [7],
      delivery: 'unknown',
      provenance: 'read-or-notification',
      receipt
    }
  }
  const raw = JSON.stringify(row).replace('"receivedAtMonotonicMs":42', '"receivedAtMonotonicMs":42.0')
  const bytes = Buffer.byteLength(raw)
  const access = {
    prepare: async () => `{"ok":true,"value":{"token":"h10:1","records":[${raw}],"bytes":${bytes},"more":false}}`,
    acknowledge: jest.fn()
  }
  const controller = createNativeContinuationRecordingController(access, 'ubm-mobile')
  const limits = { maxItems: 1, maxBytes: bytes }
  const prepared = await controller.prepareOrdered('h10', limits)
  expect(prepared.bytes).toBe(bytes)
  expect(prepared.records[0].record).toEqual({ ...row.record, bytes: Uint8Array.of(7) })
  expect(Object.isFrozen(prepared.records[0].record.receipt)).toBe(true)
  expect(await controller.prepareOrdered('h10', limits)).toEqual(prepared)
  expect(access.acknowledge).not.toHaveBeenCalled()
})

test('native ordered prepare decodes raw envelope and retains exact recorded byte count', async () => {
  const row = {
    ordinal: 1,
    metadata: {
      kind: 'ordered',
      version: 1,
      recordingId: 'h10',
      peerId: 'peer',
      collectionId: '1',
      sourceGeneration: { kind: 'counter', value: '4' },
      deliveryId: '1'
    },
    record: { kind: 'loss', scope: { kind: 'group' }, unit: 'values', count: null, bytes: null }
  }
  const value = { token: 'h10:1', records: [row], bytes: size([row]), more: false }
  const controller = createNativeContinuationRecordingController(
    { prepare: async () => JSON.stringify({ ok: true, value }) },
    'ubm-mobile'
  )
  const prepared = await controller.prepareOrdered('h10', { maxItems: 1, maxBytes: 4096 })
  expect(prepared.records[0].record).toEqual(row.record)
  expect(prepared.bytes).toBe(value.bytes)
})

test('ordered recording context preserves exact public-member mapping and rejects drift', () => {
  const { parseOrderedRecordingContext } = require('../../../src/core/ordered-recording')
  const context = {
    kind: 'ordered-recording',
    version: 1,
    peerId: 'peer',
    connectionGeneration: 'connection',
    databaseGeneration: 'database',
    maxItems: 8,
    maxBytes: 4096,
    maxControls: 4,
    members: [
      {
        memberId: '18446744073709551615',
        publicMemberId: 'heart',
        selector: {
          serviceUuid: 'service',
          serviceOccurrence: '2',
          characteristicUuid: 'characteristic',
          characteristicOccurrence: '18446744073709551615'
        },
        delivery: 'notification',
        preference: null
      }
    ]
  }
  const result = parseOrderedRecordingContext(context)
  expect(result).toEqual(context)
  context.members[0].publicMemberId = 'modified'
  expect(result.members[0].publicMemberId).toBe('heart')
  expect(() => parseOrderedRecordingContext({ ...context, version: 3 })).toThrow()
  expect(() =>
    parseOrderedRecordingContext({
      ...context,
      members: [{ ...context.members[0], selector: { ...context.members[0].selector, serviceOccurrence: null } }]
    })
  ).toThrow()
  expect(() =>
    parseOrderedRecordingContext({ ...context, members: [...context.members, context.members[0]] })
  ).toThrow()
  expect(() =>
    parseOrderedRecordingContext({
      ...context,
      members: [{ ...context.members[0], selector: { ...context.members[0].selector, extra: true } }]
    })
  ).toThrow()
})
