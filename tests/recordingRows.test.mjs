import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'
import * as vue from 'vue'
import { parse, compileScript } from 'vue/compiler-sfc'

// Compile the same pure presentation helper used by TaskList, without a browser.
const source = readFileSync(new URL('../src/utils/recordingRows.ts', import.meta.url), 'utf8')
const compiled = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText
const { recordingRows } = await import(`data:text/javascript;base64,${Buffer.from(compiled).toString('base64')}`)

function session(overrides = {}) {
  return { id: 42, room_id: 1, status: 'recording', start_time: '2026-09-25 00:00:00', trigger: 'auto',
    file_path: null, segment_output: { duration_secs: 3600 }, segments: [], ...overrides }
}
function segment(index, overrides = {}) {
  return { id: 100 + index, task_id: 42, segment_index: index, file_path: `anchor_part00${index}.flv`,
    status: 'completed', conversion_state: 'idle', deleted: false, conversion_error: null,
    start_time: `2026-09-25 0${index}:00:00`, ...overrides }
}

test('open and reveal send only record IDs and an action, even when the displayed path is stale', async () => {
  const component = readFileSync(new URL('../src/components/TaskList.vue', import.meta.url), 'utf8')
  const script = compileScript(parse(component).descriptor, { id: 'task-file-test' })
  const code = ts.transpileModule(script.content, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText
  const store = vue.reactive({ settings: {}, tasks: [
    session({ id: 9, status: 'completed', segment_output: null, file_path: 'D:/旧位置/旧文件.flv' }),
    session({ segments: [segment(1), segment(2, { status: 'recording' })] }),
  ] })
  const calls = [], errors = []
  const dependencies = {
    vue, pinia: { storeToRefs: vue.toRefs }, '../utils/recordingRows': { recordingRows },
    './TaskQuality.vue': {},
    '../stores/recorder': { useRecorderStore: () => store },
    '@element-plus/icons-vue': {},
    'element-plus': { ElMessage: { error: e => errors.push(e) } },
    '@tauri-apps/api/core': { invoke: async (name, args) => {
      calls.push([name, args])
      if (calls.length === 3) throw '找不到录制文件'
    } },
  }
  const exports = {}
  new Function('require', 'exports', code)(name => {
    assert.ok(name in dependencies, name)
    return dependencies[name]
  }, exports)
  const state = exports.default.setup({}, { expose() {} })
  const rows = state.tasks.value
  const whole = rows.find(row => row.id === 9)
  const part = rows.find(row => row.segmentId === 101)
  assert.equal(state.canAccessFile(whole), true)
  assert.equal(state.canAccessFile(part), true)
  assert.equal(state.canAccessFile(rows.find(row => row.segmentId === 102)), false)
  await state.openRecording(whole, 'open')
  await state.openRecording(part, 'reveal')
  await state.openRecording(part, 'open')
  assert.deepEqual(calls, [
    ['open_recording_file', { taskId: 9, segmentId: null, reveal: false }],
    ['open_recording_file', { taskId: 42, segmentId: 101, reveal: true }],
    ['open_recording_file', { taskId: 42, segmentId: 101, reveal: false }],
  ])
  assert.deepEqual(errors, ['找不到录制文件'])
})

test('each segment is a row and stopping the active segment still addresses the parent session', () => {
  const task = session({ segments: [segment(1, { conversion_state: 'converting' }), segment(2, { status: 'recording' })] })
  const rows = recordingRows([task])
  assert.equal(rows.length, 2)
  assert.equal(rows[0].segmentIndex, 2)
  assert.equal(rows[0].id, 42)
  assert.equal(rows[0].segmentId, 102)
  assert.equal(rows[0].status, 'recording')
  assert.equal(rows[1].status, 'finalizing')
  assert.equal(rows[1].conversionState, 'converting')
  assert.equal(task.status, 'recording')
})

test('single recordings and all segments keep their own session quality', () => {
  const quality = { video: { codec: 'H.265', resolution: { width: 1440, height: 1080 } } }
  const rows = recordingRows([
    session({ recording_quality: quality, segments: [segment(1), segment(2, { status: 'recording' })] }),
    session({ id: 43, segment_output: null, recording_quality: quality }),
    session({ id: 44, status: 'completed', recording_quality: null }),
  ])
  assert.equal(rows.length, 4)
  for (const row of rows) assert.equal(row.recording_quality, row.id === 44 ? null : quality)
})

test('single-file conversion locks file actions without keeping the room in finalization', () => {
  for (const conversion_state of ['queued', 'converting', 'failed']) {
    const task = session({ status: 'completed', segment_output: null, file_path: 'done.flv', conversion_state })
    const [row] = recordingRows([task])
    assert.equal(row.conversionState, conversion_state)
    assert.equal(row.status, conversion_state === 'failed' ? 'completed' : 'finalizing')
    assert.equal(task.status, 'completed')
  }
})

test('deleted segments stay hidden without showing an extra parent row', () => {
  assert.deepEqual(recordingRows([session({ segments: [segment(1, { deleted: true })] })]), [])
})

test('recovered single files and segments retain their original trigger and predecessor marker', () => {
  const rows = recordingRows([
    session({ id: 43, trigger: 'manual', recovery_from_task_id: 40, segment_output: null, file_path: 'new.flv' }),
    session({ id: 44, trigger: 'auto', recovery_from_task_id: 41, segments: [segment(1)] }),
  ])
  assert.equal(rows.find(row => row.id === 43).recovery_from_task_id, 40)
  assert.equal(rows.find(row => row.id === 43).trigger, 'manual')
  assert.equal(rows.find(row => row.id === 44).recovery_from_task_id, 41)
  assert.equal(rows.find(row => row.id === 44).trigger, 'auto')
})

test('old single-file history and start failures remain accessible', () => {
  const legacy = session({ id: 8, segment_output: null, status: 'completed', file_path: 'old.flv' })
  const failed = session({ id: 9, status: 'failed' })
  const rows = recordingRows([legacy, failed])
  assert.equal(rows.length, 2)
  assert.equal(rows[0].rowKey, 'task-9')
  assert.equal(rows[1].file_path, 'old.flv')
  assert.equal(rows[1].segmentId, undefined)
})

test('closing a session disables the last segment stop button but retains completed and failed conversions', () => {
  const rows = recordingRows([session({ status: 'finalizing', segments: [
    segment(1, { conversion_state: 'failed', conversion_error: 'failure' }), segment(2, { status: 'recording' }),
  ] })])
  assert.equal(rows[0].status, 'finalizing')
  assert.equal(rows[1].status, 'completed')
  assert.equal(rows[1].conversionError, 'failure')
  assert.equal(rows[1].file_path, 'anchor_part001.flv')
})
