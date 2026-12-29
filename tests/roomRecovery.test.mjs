import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import * as vue from 'vue'
import { renderToString } from 'vue/server-renderer'
import { parse, compileScript, compileTemplate } from 'vue/compiler-sfc'
import ts from 'typescript'

function evaluate(source, dependencies) {
  const compiled = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText
  const exports = {}
  new Function('require', 'exports', compiled)(name => { assert.ok(name in dependencies, name); return dependencies[name] }, exports)
  return exports
}

async function fixture(recording, recordingWarnings = {}, conversionState, withDuplicate = false, overrides = {}) {
  const source = readFileSync(new URL('../src/components/RoomList.vue', import.meta.url), 'utf8')
  const { descriptor } = parse(source)
  const script = compileScript(descriptor, { id: 'room-test' })
  const template = compileTemplate({ source: descriptor.template.content, filename: 'RoomList.vue', id: 'room-test', compilerOptions: { bindingMetadata: script.bindings } })
  assert.deepEqual(template.errors, [])
  const stopped = [], cancelled = [], started = []
  const room = { id: 1, platform: 'douyin', room_id: '123', anchor_name: '主播', room_title: '直播', is_live: true, auto_monitor_mode: 'continuous', auto_record_enabled: true }
  const previous = { id: 10, room_id: 1, status: conversionState ? 'completed' : 'finalizing', conversion_state: conversionState }
  const store = vue.reactive({
    rooms: withDuplicate ? [room, { ...room, id: 2 }] : [room],
    tasks: [previous, ...(recording ? [{ id: 11, room_id: 1, status: 'recording' }] : [])],
    recoveries: conversionState ? {} : { 1: { recovery_id: 5, task_id: recording ? 11 : 10, phase: recording ? 'recording' : 'confirming', revision: 2 } },
    recordingWarnings, settings: {}, loading: false, isRefreshingAll: false,
    startingRoomIds: new Set(), unconfirmedRoomIds: new Set(), waitingToRetry: false,
    ...overrides,
    async cancelRecovery(id) { cancelled.push(id) },
    async startRecord(id) { started.push(id) },
    async stopRecord(id) { stopped.push(id); return { status: 'completed' } },
  })
  const helpers = evaluate(readFileSync(new URL('../src/utils/recovery.ts', import.meta.url), 'utf8'), {})
  const dependencies = {
    vue, pinia: { storeToRefs: value => vue.toRefs(value) }, '../utils/recovery': helpers,
    '../stores/recorder': { useRecorderStore: () => store },
    '@element-plus/icons-vue': Object.fromEntries(['Plus', 'Delete', 'VideoPlay', 'VideoPause', 'Refresh', 'Timer', 'Setting'].map(name => [name, { render: () => null }])),
    'element-plus': { ElMessage: { success() {}, error(message) { throw new Error(message) } }, ElMessageBox: {} },
  }
  const component = evaluate(script.content, dependencies).default
  component.render = evaluate(template.code, dependencies).render
  const setup = component.setup
  let state
  component.setup = (props, context) => (state = setup(props, context))
  const app = vue.createSSRApp(component)
  for (const name of new Set(source.match(/el-[a-z-]+(?=[\s/>])/g))) {
    app.component(name, { inheritAttrs: false, setup(_, { slots, attrs }) {
      return () => name === 'el-dialog' ? null : vue.h(name === 'el-button' ? 'button' : 'div', attrs, [slots.header?.(), slots.default?.()])
    } })
  }
  return { html: (await renderToString(app)).replace(/<!--[\s\S]*?-->/g, ''), state, started, stopped, cancelled, room, store }
}

test('pending start disables recording and ignores a second click', async () => {
  const { html, state, room, started } = await fixture(false, {}, 'idle', false, { startingRoomIds: new Set([1]) })
  assert.match(html, /class="record-btn"[^>]*disabled[^>]*aria-busy="true"/)
  assert.match(html, /获取中…/)
  await state.toggleRecord(room)
  assert.deepEqual(started, [])
})

test('an unconfirmed live room shows the previous result without a live indicator', async () => {
  const { html, state, room } = await fixture(false, {}, 'idle', false, {
    unconfirmedRoomIds: new Set([1]), rooms: [{ id: 1, room_id: '123', is_live: true }],
  })
  assert.match(html, /1 个待确认.*重试失败项/s)
  assert.match(html, /待确认.*上次显示为直播中/s)
  assert.doesNotMatch(html, /live-dot|room-status live|room-avatar live/)
  assert.match(state.lastStatus({ ...room, last_live_check_at: '2026-12-28T23:45:00Z' }), /上次 .*:45.*直播中/)
})

test('enter during a pending add cannot submit twice or clear a new link', async () => {
  const { state, store } = await fixture(false)
  const added = []
  store.addRoom = async url => {
    store.loading = true
    added.push(url)
    await Promise.resolve()
    store.loading = false
  }
  state.newUrl.value = '  https://live.douyin.com/123  '
  const first = state.handleAdd()
  const second = state.handleAdd()
  state.newUrl.value = 'https://live.douyin.com/456'
  await Promise.all([first, second])
  assert.deepEqual(added, ['https://live.douyin.com/123'])
  assert.equal(state.newUrl.value, 'https://live.douyin.com/456')
})

test('old duplicate cards show who monitors and preserve the active stop button', async () => {
  const idle = await fixture(false, {}, 'converting', true)
  assert.equal(idle.html.match(/历史重复项/g)?.length, 2)
  assert.match(idle.html, /由卡片 #1 检测开播/)
  const { html } = await fixture(true, {}, undefined, true)
  const buttons = html.match(/<button[^>]*class="record-btn"[^>]*>/g)
  assert.equal(buttons.length, 2)
  assert.doesNotMatch(buttons[0], /disabled/)
  assert.match(buttons[1], /disabled/)
  assert.match(html, /卡片 #1 正在录制/)
})

test('queued and running MP4 conversions leave the record button enabled', async () => {
  for (const conversion of ['queued', 'converting']) {
    const { html, state, started, room } = await fixture(false, {}, conversion)
    const button = html.match(/<button[^>]*class="record-btn"[^>]*>/)?.[0]
    assert.ok(button)
    assert.doesNotMatch(button, /disabled/)
    assert.doesNotMatch(html, /收尾中/)
    await state.toggleRecord(room)
    assert.deepEqual(started, [1])
  }
})

test('only the current recording shows its health warning', async () => {
  const warnings = { 10: '旧任务已停止', 11: '录制进度已停滞' }
  const { html } = await fixture(true, warnings)
  assert.match(html, /录制进度已停滞/)
  assert.doesNotMatch(html, /旧任务已停止/)
  assert.doesNotMatch((await fixture(false, warnings)).html, /录制进度已停滞|旧任务已停止/)
})

test('pending recovery has a stop-recovery action with a monitoring reminder', async () => {
  const { html, state, cancelled } = await fixture(false)
  assert.match(html, /正在确认直播状态/)
  assert.match(html, /停止恢复仍保留监控/)
  assert.match(html, />停止恢复<\/button>/)
  await state.stopRecovery(1)
  assert.deepEqual(cancelled, [1])
})

test('new capture stop stays enabled while an old task is finalizing', async () => {
  const { html, state, stopped, room } = await fixture(true)
  assert.equal(state.isFinalizing(1), false)
  const button = html.match(/<button[^>]*class="record-btn"[^>]*>/)?.[0]
  assert.ok(button)
  assert.doesNotMatch(button, /disabled/)
  assert.doesNotMatch(html, />停止恢复<\/button>/)
  await state.toggleRecord(room)
  assert.deepEqual(stopped, [11])
})
