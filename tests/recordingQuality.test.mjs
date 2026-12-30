import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'
import * as vue from 'vue'
import { parse, compileScript } from 'vue/compiler-sfc'
import { renderToString } from 'vue/server-renderer'

const read = path => readFileSync(new URL('../src/' + path, import.meta.url), 'utf8')
function evaluate(source, modules = {}) {
  const exports = {}
  const code = ts.transpileModule(source, { compilerOptions: {
    module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
  } }).outputText
  new Function('require', 'exports', code)(name => {
    assert.ok(name in modules, name)
    return modules[name]
  }, exports)
  return exports
}

const helpers = evaluate(read('utils/recordingQuality.ts'))
const dependencies = {
  vue,
  '../utils/recordingQuality': helpers,
  '../constants/quality': evaluate(read('constants/quality.ts')),
}
const quality = {
  requested_quality: 'ORIGIN', video_codec: 'prefer_h265', attempts: 3,
  source: { width: 1440, height: 1088 },
  video: { codec: 'H.264', resolution: { width: 960, height: 720 }, fps: 18.012 },
}

test('only a measured short side of 720 or less with a higher source and original preference warns', () => {
  for (const q of [
    null, { ...quality, source: null }, { ...quality, video: null },
    { ...quality, source: { width: 720, height: 1280 } },
    { ...quality, requested_quality: 'HD1' },
    { ...quality, video: { ...quality.video, resolution: { width: 1440, height: 1080 } } },
  ]) assert.equal(helpers.qualityWarning('主播', q), null)
  const portrait = { ...quality, video: { codec: 'H.265', resolution: { width: 720, height: 1280 } } }
  assert.match(helpers.qualityWarning('主播', portrait), /主播.*1440×1088.*3 次.*720×1280.*H\.265/)
})

function qualityRenderer() {
  const { descriptor } = parse(read('components/TaskQuality.vue'))
  const script = compileScript(descriptor, { id: 'quality', inlineTemplate: true })
  const component = evaluate(script.content, { ...dependencies, '@element-plus/icons-vue': {
    WarningFilled: { render: () => null },
  } }).default
  return async function render(quality) {
    const app = vue.createSSRApp(component, { quality })
    app.component('el-tooltip', { render() { return vue.h('div', [this.$slots.default(), this.$slots.content()]) } })
    app.component('el-icon', { render: () => null })
    app.component('el-dialog', { render() { return vue.h('section', this.$slots.default()) } })
    return renderToString(app)
  }
}

const render = qualityRenderer()

test('task tooltip distinguishes actual dimensions, source, saved preferences and unknown output', async () => {
  const html = await render(quality)
  for (const text of ['limited', '原画', '优先 H.265', '1440×1088', '960×720', 'H.264', '18.012 FPS', '3 次']) {
    assert.ok(html.includes(text), text)
  }
  const missing = await render({ ...quality, video: null })
  assert.match(missing, /画质未知/)
  assert.doesNotMatch(missing, /limited|960×720/)
  assert.match(missing, /视频编码<\/dt><dd>未检测到/)
  assert.match(html, /H\.264 最高分辨率<\/dt><dd>未记录/)
  assert.match(html, /H\.265 最高分辨率<\/dt><dd>未记录/)
  const codec_resolutions = {
    h264: { known: { width: 952, height: 720 } },
    h265: { known: { width: 1440, height: 1080 } },
  }
  const grouped = await render({ ...quality, codec_resolutions })
  const sections = grouped.match(/<dl\b.*?<\/dl>/gs)
  assert.equal(sections.length, 3)
  assert.doesNotMatch(grouped, /查看画质获取过程|aria-haspopup="dialog"/)
  const round = {
    session_id: 'AB1234CDEF98', stream_id: 'F320577BD741', session_source: '复用缓存',
    request_id: 'sample-1', elapsed_ms: 200, http_status: 200, selected_tier: 'ORIGIN',
    codec: 'hevc', resolution: codec_resolutions.h265.known, reason: '分辨率更高', outcome: '首次获取',
    codec_resolutions,
  }
  const detail = await render({ ...quality, codec_resolutions, diagnostics: {
    selected_round: 2, elapsed_ms: 640, cache_updated: true, stop_reason: '已完成两次复查',
    rounds: [
      { ...round, request_id: 'sample-0', session_id: 'first', stream_id: 'not-selected' },
      { ...round, session_source: '重新获取', outcome: '优于此前结果' },
      { ...round, request_id: 'sample-2', session_id: null, stream_id: null, outcome: '请求失败' },
    ],
  } })
  const hover = detail.match(/<dl\b.*?<\/dl>/gs)[3]
  assert.match(hover, /AB1234CDEF98.*重新获取.*F320577BD741.*第 2 次.*640 ms/s)
  assert.doesNotMatch(hover, /first|not-selected/)
  assert.match(detail, /<span[^>]*role="button"[^>]*aria-haspopup="dialog"/)
  assert.match(detail, /<button[^>]*type="button"[^>]*aria-haspopup="dialog"[^>]*>.*?查看画质获取过程\s*<\/button>/s)
  const panel = detail.slice(detail.indexOf('class="quality-history"'))
  assert.match(panel, /实际录制.*960×720.*H\.264.*18\.012 FPS.*推流标注.*1440×1088.*采用第 2 次/s)
  assert.match(panel, /H\.264 最高.*H\.265 最高.*耗时/s)
  const rows = panel.match(/<tr\b[^>]*>.*?<\/tr>/gs).slice(1)
  assert.equal(rows.length, 3)
  assert.equal(rows.filter(row => row.includes('class="chosen"')).length, 1)
  assert.match(rows[1], /class="chosen".*第 2 次.*952×720.*1440×1080.*原画 H\.265.*200 ms/s)
  assert.match(rows[2], /请求失败/)
  assert.doesNotMatch(rows.join(''), /sample-|AB1234CDEF98|F320577BD741/)
  assert.match(panel, /<details class="requests"><summary[^>]*>请求明细<\/summary>/)
  assert.doesNotMatch(panel, /<details[^>]* open/)
  assert.equal((panel.match(/class="ids"/g) ?? []).length, 3)
  assert.doesNotMatch(panel, /未检测到分辨率/)
  const single = await render({
    ...quality, video: null, video_codec: 'h264_only', attempts: 1, codec_resolutions,
    diagnostics: {
      selected_round: 1, elapsed_ms: 200, cache_updated: false, stop_reason: '无需复查',
      rounds: [{ ...round, codec: 'h264', resolution: codec_resolutions.h264.known }],
    },
  })
  const singlePanel = single.slice(single.indexOf('class="quality-history"'))
  assert.match(singlePanel, /未检测到分辨率.*952×720.*仅 H\.264 模式.*无需复查.*共 1 次/s)
  assert.doesNotMatch(singlePanel, /1440×1080|写入缓存|改写会话缓存|FPS|采用第 1 次/)
  assert.match(panel, /sample-0.*1440×1080.*优于此前结果.*sample-1.*请求失败.*sample-2.*已将选中会话写入缓存/s)
  assert.match(sections[0], /画质偏好.*实际选用档位.*编码偏好/s)
  assert.match(sections[1], /主播推流.*H\.264 最高分辨率<\/dt><dd>952×720.*H\.265 最高分辨率<\/dt><dd>1440×1080.*画质获取次数/s)
  assert.match(sections[2], /实际录制分辨率.*960×720.*视频编码.*H\.264.*开录时帧率/s)
  const strict = await render({ ...quality, codec_resolutions, video_codec: 'h264_only' })
  assert.match(strict, /H\.265 最高分辨率<\/dt><dd>仅 H\.264 模式/)
  assert.doesNotMatch(strict, /1440×1080/)
  const unknown = await render({ ...quality, codec_resolutions: { h264: 'unknown', h265: 'not_provided' } })
  assert.match(unknown, /H\.264 最高分辨率<\/dt><dd>未知/)
  assert.match(unknown, /H\.265 最高分辨率<\/dt><dd>未提供/)
  const badge = html => html.split('<dl')[0]
  assert.doesNotMatch(badge(html), /原画/)
  assert.match(html, /实际选用档位<\/dt><dd>未记录/)
  const chosen = await render({ ...quality, requested_quality: 'FULL_HD1', selected_tier: 'HD1', highest_tier: 'ORIGIN' })
  assert.match(badge(chosen), /超清.*960×720.*H\.264/)
  assert.doesNotMatch(badge(chosen), /蓝光|原画/)
  assert.match(chosen, /画质偏好<\/dt><dd>蓝光/)
  assert.match(chosen, /本次获取的最高档位<\/dt><dd>原画/)
  assert.match(chosen, /实际选用档位<\/dt><dd>超清/)
  const original720 = await render({ ...quality, selected_tier: 'ORIGIN', highest_tier: 'ORIGIN' })
  assert.match(badge(original720), /原画.*limited.*960×720/)
  const noDimensions = await render({ ...quality, video: null, selected_tier: 'SD2', highest_tier: 'HD1' })
  assert.match(badge(noDimensions), /高清.*分辨率未知/)
})

test('origin footnotes follow the unmarked codec and round, including old selected origins', async () => {
  const full = { width: 1920, height: 1080 }
  const hd = { width: 1280, height: 720 }
  const known = { h264: { known: hd }, h265: { known: full } }
  const round = { stream_id: 'stream', selected_tier: 'ORIGIN', codec: 'hevc', resolution: full,
    reason: 'H.265 原画达到推流分辨率，按偏好选用', outcome: '首次获取', codec_resolutions: known }
  const show = async (rounds, video_codec = 'prefer_h265') => {
    const html = await render({ ...quality, video_codec, source: full, selected_tier: 'ORIGIN',
      video: { codec: 'H.265', resolution: full }, codec_resolutions: rounds[0].codec_resolutions,
      diagnostics: { selected_round: 1, rounds, stop_reason: '已达到推流分辨率' } })
    return html.replace(/<!--[\s\S]*?-->/g, '').split('class="quality-history"')
  }
  const unmarked = { ...round, codec_resolutions: { ...known, h264_origin_unmarked: true } }
  const [tooltip, panel] = await show([unmarked, round])
  assert.match(tooltip, /1280×720<sup[^>]*>\*<\/sup>/)
  assert.match(tooltip, /仅统计已标注档位/)
  assert.match(panel, /实际录制.*1920×1080.*H\.265/s)
  assert.match(panel, /1280×720<sup[^>]*>\*<\/sup>.*1920×1080<\/td>.*原画 H\.265/s)
  assert.equal(panel.match(/<sup/g)?.length, 1)
  assert.match(panel, /H\.264 原画未标注分辨率.*请以实际录制为准/)
  assert.match(panel, /按偏好选用/)

  const legacy = { ...round, codec: 'h264', resolution: null }
  const [legacyHover, legacyPanel] = await show([legacy], 'auto')
  assert.match(legacyHover, /1280×720<sup/)
  assert.match(legacyPanel, /1280×720<sup/)
  const hevc = { ...round, codec_resolutions: { ...known, h265_origin_unmarked: true } }
  assert.match((await show([hevc]))[1], /1920×1080<sup.*H\.265 原画未标注分辨率/s)
  assert.doesNotMatch((await show([hevc], 'h264_only')).join(''), /<sup|原画未标注分辨率/)
  for (const plain of [round, { ...legacy, selected_tier: 'HD1' },
    { ...unmarked, codec_resolutions: { ...unmarked.codec_resolutions, h264: 'unknown' } },
    { ...unmarked, codec_resolutions: { ...unmarked.codec_resolutions, h264: 'not_provided' } }]) {
    assert.doesNotMatch((await show([plain])).join(''), /<sup|原画未标注分辨率/)
  }
})

test('one warning per capture even if the start reply is late, segments rotate or recovery repeats', async () => {
  const events = {}, warnings = []
  const task = { id: 1, room_id: 5, status: 'recording', recording_quality: quality }
  const { useRecorderStore } = evaluate(read('stores/recorder.ts'), {
    ...dependencies, pinia: { defineStore: (_, setup) => setup },
    '../utils/recovery': {}, 'element-plus': { ElMessage: { warning: message => warnings.push(message) } },
    '@tauri-apps/api/event': { listen: async (name, handler) => { events[name] = handler; return () => {} } },
    '@tauri-apps/api/core': { invoke: async command => {
      if (command === 'get_recording_recoveries') return []
      if (command === 'get_tasks') return [task]
      assert.equal(command, 'start_record')
      events['recording-status-changed']({ payload: { reason: 'quality_detected', task } })
      return { ...task, recording_quality: null }
    } },
  })
  const store = useRecorderStore()
  store.rooms.value = [{ id: 5, anchor_name: '鱼酸酸' }]
  await store.listenRecordingEvents()
  await store.startRecord(5)
  const detected = task => events['recording-status-changed']({ payload: { reason: 'quality_detected', task } })
  events['recording-segments-changed']({ payload: { ...task, recording_quality: null } })
  assert.equal(store.tasks.value[0].recording_quality.video.codec, 'H.264')
  detected(task)
  detected({ ...task, id: 2, recovery_from_task_id: 1 })
  await store.loadTasks()
  assert.equal(warnings.length, 1)
  assert.match(warnings[0], /鱼酸酸.*3 次.*960×720.*H\.264/)
})
