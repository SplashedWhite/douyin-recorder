import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'
import * as vue from 'vue'
import * as pinia from 'pinia'

const source = readFileSync(new URL('../src/stores/recorder.ts', import.meta.url), 'utf8')
const compiled = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText
const nextTurn = () => new Promise(resolve => setImmediate(resolve))

function deferred() {
  let resolve, reject
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail })
  return { promise, resolve, reject }
}

function room(id, revision = 1, extra = {}) {
  return { id, snapshot_revision: revision, auto_record_revision: 0, is_live: true,
    auto_record_enabled: false, last_live_check_at: 'old', ...extra }
}

function task(id, revision, status = 'recording', extra = {}) {
  return { id, room_id: 1, snapshot_revision: revision, status, recording_quality: null, ...extra }
}

async function fixture(handlers) {
  const timers = [], events = {}, messages = []
  const modules = {
    vue, pinia, '../constants/quality': {}, '../utils/recovery': {},
    '../utils/recordingQuality': { isQualityLimited: () => false, qualityWarning: () => null },
    'element-plus': { ElMessage: { success: message => messages.push(message) } },
    '@tauri-apps/api/event': { listen: async (name, fn) => { events[name] = fn; return () => {} } },
    '@tauri-apps/api/core': { invoke: async (name, args) => {
      if (name === 'get_recording_recoveries') return []
      assert.ok(name in handlers, name)
      return handlers[name](args)
    } },
  }
  const exports = {}
  new Function('require', 'exports', 'setTimeout', compiled)(
    name => { assert.ok(name in modules, name); return modules[name] },
    exports, (resume, ms) => timers.push({ resume, ms }),
  )
  const store = exports.useRecorderStore(pinia.createPinia())
  store.rooms = [room(1), room(2)]
  await store.listenRecordingEvents()
  const emit = (name, payload) => events[name]({ payload })
  const status = (task, reason = 'stream_ended', message = null) =>
    emit('recording-status-changed', { task, reason, message })
  return { store, timers, emit, status, messages }
}

test('shared rejection pauses dispatch then refreshes all unresolved rooms with at most two requests', async () => {
  const calls = []
  let inFlight = 0, peak = 0, blocked = true
  const { store, timers } = await fixture({ refresh_room: async ({ roomId }) => {
    calls.push(roomId)
    peak = Math.max(peak, ++inFlight)
    await nextTurn()
    inFlight--
    if (blocked) throw { pause_batch_ms: 5000, message: 'HTTP 444' }
    return room(roomId, 2, { last_live_check_at: 'new', is_live: false })
  } })
  store.rooms = Array.from({ length: 21 }, (_, i) => room(i + 1))
  const first = store.refreshAllRooms()
  const duplicate = store.refreshAllRooms()
  await nextTurn()
  assert.deepEqual(calls, [1, 2])
  assert.equal(store.unconfirmedRoomIds.size, 21)
  assert.equal(store.waitingToRetry, true)
  assert.equal(timers.length, 1)
  assert.equal(timers[0].ms, 5000)
  blocked = false
  timers[0].resume()
  const result = await first
  assert.deepEqual(result, await duplicate)
  assert.equal(result.succeeded, 21)
  assert.equal(peak, 2)
  assert.equal(calls.length, 23)
  assert.equal(store.unconfirmedRoomIds.size, 0)
  assert.equal(store.isRefreshingAll, false)
  assert.ok(store.rooms.every(item => !item.is_live))
})

test('isolated failures receive one retry and manual retry targets only unconfirmed rooms', async () => {
  const calls = []
  let blocked = true
  const { store, timers } = await fixture({ refresh_room: ({ roomId }) => {
    calls.push(roomId)
    if (roomId === 2 && blocked) throw { message: '暂时不可用', pause_batch_ms: 0 }
    return room(roomId, 2, { last_live_check_at: 'new' })
  } })
  store.rooms.push(room(3, 1, { auto_record_enabled: true }), room(4))
  const pending = store.refreshAllRooms()
  await nextTurn()
  assert.deepEqual(calls, [1, 2, 4])
  assert.equal(timers[0].ms, 2000)
  timers[0].resume()
  assert.deepEqual(await pending, { total: 4, eligible: 3, succeeded: 2, failed: 1, skipped: 0 })
  assert.deepEqual(calls, [1, 2, 4, 2])
  assert.deepEqual([...store.unconfirmedRoomIds], [2])
  assert.equal(store.rooms[1].last_live_check_at, 'old')
  blocked = false
  assert.equal((await store.refreshAllRooms(true)).succeeded, 1)
  assert.deepEqual(calls, [1, 2, 4, 2, 2])
  assert.equal(store.unconfirmedRoomIds.size, 0)
})

test('a persistent shared failure stops after one retry and rechecks eligibility during backoff', async () => {
  const calls = []
  const { store, timers, emit } = await fixture({
    refresh_room: ({ roomId }) => { calls.push(roomId); throw { pause_batch_ms: 5000 } },
    delete_room: () => {},
  })
  store.rooms = [1, 2, 3, 4, 5, 6].map(id => room(id))
  const batch = store.refreshAllRooms()
  await nextTurn()
  await store.deleteRoom(1)
  emit('room-auto-recording-changed', { room: room(2, 2, { auto_record_enabled: true }) })
  emit('room-auto-recording-changed', { room: room(3, 3, { last_live_check_at: 'new' }) })
  timers[0].resume()
  assert.deepEqual(await batch, { total: 6, eligible: 6, succeeded: 0, failed: 3, skipped: 3 })
  assert.deepEqual(calls, [1, 2, 4, 5])
  assert.equal(timers.length, 1)
  assert.ok(!store.unconfirmedRoomIds.has(1) && !store.unconfirmedRoomIds.has(3))
  assert.equal(store.waitingToRetry, false)
})

test('a skipped refresh does not confirm stale data, a newer live check clears the warning', async () => {
  const reply = deferred()
  const { store, emit } = await fixture({ refresh_room: () => reply.promise })
  store.unconfirmedRoomIds.add(1)
  const pending = store.refreshAllRooms(true)
  reply.resolve(room(1, 2, { auto_record_revision: 1 }))
  assert.equal((await pending).skipped, 1)
  assert.ok(store.unconfirmedRoomIds.has(1))
  emit('room-auto-recording-changed', { room: room(1, 3, { auto_record_revision: 2, last_live_check_at: 'new' }) })
  assert.equal(store.unconfirmedRoomIds.size, 0)
})

test('start lock is per room, covers a failed start and releases after success or failure', async () => {
  const reply = deferred()
  const calls = []
  const { store } = await fixture({
    start_record: ({ roomId }) => {
      calls.push(roomId)
      return roomId === 1 && calls.length === 1 ? reply.promise : task(roomId, 2, 'recording', { room_id: roomId })
    },
    get_tasks: () => [task(2, 3, 'recording', { room_id: 2 })],
  })
  const starting = store.startRecord(1)
  assert.ok(store.startingRoomIds.has(1))
  assert.equal(await store.startRecord(1), false)
  assert.equal(await store.startRecord(2), true)
  assert.deepEqual(calls, [1, 2])
  reply.reject(new Error('模拟启动失败'))
  await assert.rejects(starting, /模拟启动失败/)
  assert.equal(store.startingRoomIds.size, 0)
  assert.equal(await store.startRecord(1), true)
  assert.equal(store.startingRoomIds.size, 0)
})

test('late start, list and segment snapshots cannot undo completion or drop a new recording', async () => {
  const start = deferred(), list = deferred()
  const { store, status, emit, messages } = await fixture({
    start_record: () => start.promise, get_tasks: () => list.promise,
  })
  const loading = store.loadTasks()
  const starting = store.startRecord(1)
  status(task(1, 5, 'completed', { file_path: 'output.mp4' }))
  status(task(2, 6, 'recording', { room_id: 2 }), 'auto_started')
  start.resolve(task(1, 1))
  assert.equal(await starting, false)
  list.resolve([task(1, 2)])
  await loading
  emit('recording-segments-changed', task(1, 3, 'finalizing'))
  status(task(1, 4), 'auto_started', '过时的消息')
  assert.deepEqual(store.tasks.map(row => [row.id, row.status]), [[2, 'recording'], [1, 'completed']])
  assert.equal(store.tasks[1].file_path, 'output.mp4')
  assert.deepEqual(messages, [])
  status(task(1, 7, 'completed', { file_path: 'new.mp4' }), 'conversion_finished')
  assert.equal(store.tasks[1].file_path, 'new.mp4')
})

test('reloads, events and refresh replies cannot restore deleted tasks or rooms', async () => {
  const rooms = deferred(), tasks = deferred(), refresh = deferred()
  const { store, emit, status } = await fixture({
    get_rooms: () => rooms.promise, get_tasks: () => tasks.promise, refresh_room: () => refresh.promise,
    delete_task: () => {}, delete_room: () => {}, add_room: () => room(3, 6),
  })
  store.tasks = [task(1, 1), task(2, 1, 'completed', { room_id: 2 })]
  const loading = Promise.all([store.loadRooms(), store.loadTasks(), store.refreshRoom(1)])
  await store.deleteRoom(1, true)
  await store.deleteTask(2)
  await store.addRoom('local-test')
  emit('room-auto-recording-changed', { room: room(2, 8, { is_live: false }) })
  emit('room-auto-recording-changed', { room: room(1, 4) })
  status(task(1, 4))
  status(task(2, 4, 'completed', { room_id: 2 }))
  rooms.resolve([room(1, 2), room(2, 2)])
  tasks.resolve([task(1, 2), task(2, 2, 'completed', { room_id: 2 })])
  refresh.resolve(room(1, 3))
  await loading
  assert.deepEqual(store.tasks, [])
  assert.deepEqual(store.rooms.map(item => [item.id, item.is_live]), [[2, false], [3, true]])
})
