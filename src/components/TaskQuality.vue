<template>
  <el-tooltip popper-class="quality-popover" placement="top" :trigger="['hover', 'focus']" :show-after="200" :enterable="true" :hide-after="350"
    :disabled="detailsOpen" :trigger-keys="[]" :fallback-placements="['bottom', 'left', 'right']">
    <template #content>
      <dl class="quality-details" aria-label="画质档位与偏好">
        <dt>画质偏好</dt><dd>{{ tierName(quality.requested_quality) ?? '未知' }}</dd>
        <dt>本次获取的最高档位</dt><dd>{{ tierName(quality.highest_tier) ?? '未记录' }}</dd>
        <dt>实际选用档位</dt><dd>{{ selectedTier ?? '未记录' }}</dd>
        <dt>编码偏好</dt><dd>{{ codecNames[quality.video_codec] }}</dd>
      </dl>
      <dl class="quality-details" aria-label="抖音接口返回的画质">
        <dt>主播推流（接口标注）</dt><dd>{{ quality.source ? dimensions(quality.source) : '未提供' }}</dd>
        <template v-for="codec in codecs" :key="codec">
          <dt>{{ codecLabels[codec] }} 最高分辨率</dt>
          <dd>{{ highestResolution(quality, codec) }}<sup v-if="summaryMarks.includes(codec)" class="origin-mark">*</sup></dd>
        </template>
        <dt>画质获取次数</dt><dd>{{ quality.attempts }} 次</dd>
        <dd v-if="summaryMarks.length" class="origin-hint">* 原画未标注分辨率，仅统计已标注档位。</dd>
      </dl>
      <dl class="quality-details" aria-label="实际录制参数">
        <dt>实际录制分辨率</dt><dd>{{ video ? dimensions(video.resolution) : '未检测到' }}</dd>
        <dt>视频编码</dt><dd>{{ video?.codec ?? '未检测到' }}</dd>
        <dt>开录时帧率</dt><dd>{{ video?.fps ? `${video.fps} FPS` : '未知' }}</dd>
      </dl>
      <dl v-if="diagnostics && selectedRound" class="quality-details" aria-label="选用的会话与直播流">
        <dt>会话编号（ttwid）</dt><dd>{{ selectedRound.session_id ?? '未获取' }} · {{ selectedRound.session_source }}</dd>
        <dt>直播链接编号</dt><dd>{{ selectedRound.stream_id ?? '未获取' }}</dd>
        <dt>最终采用</dt><dd>第 {{ diagnostics.selected_round }} 次 · 共 {{ diagnostics.elapsed_ms }} ms</dd>
      </dl>
      <div v-if="limited" class="quality-note">实际录制的分辨率低于主播推流标注。</div>
      <button v-if="selectedRound" type="button" class="quality-action" aria-haspopup="dialog"
        @click="openDetails">
        查看画质获取过程
      </button>
    </template>
    <span class="quality-badges" tabindex="0" :role="selectedRound ? 'button' : undefined"
      :aria-haspopup="selectedRound ? 'dialog' : undefined"
      @click="openDetails" @keydown.enter.prevent="openDetails" @keydown.space.prevent="openDetails">
      <span v-if="selectedTier" class="quality-badge tier">{{ selectedTier }}</span>
      <template v-if="video">
        <span class="quality-badge resolution" :class="{ limited }">
          <el-icon v-if="limited" aria-label="分辨率偏低"><WarningFilled /></el-icon>
          {{ dimensions(video.resolution) }}
        </span>
        <span class="quality-badge">{{ video.codec }}</span>
      </template>
      <span v-else class="quality-badge">{{ selectedTier ? '分辨率未知' : '画质未知' }}</span>
    </span>
  </el-tooltip>
  <el-dialog v-if="diagnostics && selectedRound" v-model="detailsOpen" append-to-body destroy-on-close
    title="画质获取过程" class="quality-sheet" modal-class="quality-overlay" width="min(600px, 96vw)" align-center>
    <div class="quality-history">
      <dl class="recording-properties">
        <dt>实际录制</dt>
        <dd v-if="video" class="measured">
          <strong>{{ dimensions(video.resolution) }}</strong>
          <span>{{ video.codec }}</span>
          <span v-if="video.fps">{{ video.fps }} FPS</span>
        </dd>
        <dd v-else>未检测到分辨率</dd>
        <dt>选用档位</dt><dd>{{ selectedTier ?? '未记录' }}</dd>
        <dt>推流标注</dt><dd>{{ quality.source ? dimensions(quality.source) : '未提供' }}</dd>
        <dt>编码偏好</dt><dd>{{ codecNames[quality.video_codec] }}</dd>
      </dl>
      <p v-if="limited" class="resolution-warning">实际录制的分辨率低于主播推流标注。</p>

      <table class="quality-comparison" aria-label="各轮返回的最高分辨率与选流结果">
        <thead>
          <tr>
            <th scope="col">轮次</th>
            <th scope="col">H.264 最高</th>
            <th scope="col">H.265 最高</th>
            <th scope="col">本轮选用</th>
            <th scope="col">耗时</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="(round, i) in diagnostics.rounds" :key="round.request_id"
            :class="{ chosen: diagnostics.rounds.length > 1 && i + 1 === diagnostics.selected_round }">
            <th scope="row">第 {{ i + 1 }} 次</th>
            <td v-for="codec in codecs" :key="codec" :class="{ unavailable: typeof round.codec_resolutions[codec] !== 'object' }">
              <span v-if="codec === 'h265' && quality.video_codec === 'h264_only'" title="仅 H.264 模式" aria-label="仅 H.264 模式">—</span>
              <template v-else>{{ highestResolution({ video_codec: quality.video_codec, codec_resolutions: round.codec_resolutions }, codec) }}<sup
                v-if="markRound(round, codec)" class="origin-mark">*</sup></template>
            </td>
            <td v-if="round.stream_id">{{ tierName(round.selected_tier) }} {{ roundCodec(round) }}</td>
            <td v-else class="failed">{{ round.outcome }}</td>
            <td>{{ round.elapsed_ms }} ms</td>
          </tr>
        </tbody>
      </table>

      <div class="decision">
        <p><strong v-if="diagnostics.rounds.length > 1">采用第 {{ diagnostics.selected_round }} 次</strong>{{ diagnostics.stop_reason }}。</p>
        <span>共 {{ diagnostics.rounds.length }} 次，{{ diagnostics.elapsed_ms }} ms</span>
        <p v-if="markedCodecs" class="origin-note">* {{ markedCodecs }} 原画未标注分辨率，表中仅统计已标注的档位，请以实际录制为准。</p>
      </div>
      <details class="requests">
        <summary>请求明细</summary>
        <section v-for="(round, i) in diagnostics.rounds" :key="round.request_id" class="request">
          <header>
            <strong>第 {{ i + 1 }} 次</strong>
            <span>{{ round.session_source }}</span>
            <span class="explanation">{{ roundDescription(round) }}</span>
            <span v-if="round.http_status || round.session_http_status" class="http"
              :class="{ failed: (round.http_status ?? round.session_http_status ?? 0) >= 400 }">
              {{ round.http_status ? 'HTTP' : '会话 HTTP' }} {{ round.http_status ?? round.session_http_status }}
            </span>
          </header>
          <div class="ids">
            <span>ttwid <code>{{ round.session_id ?? '未获取' }}</code></span>
            <span>链接 <code>{{ round.stream_id ?? '未获取' }}</code></span>
            <span>请求 <code>{{ round.request_id }}</code></span>
          </div>
        </section>
        <p class="legend"><template v-if="diagnostics.rounds.length > 1">{{ cacheAction }}。</template>相同会话或链接的编号一致，签名变化也会改变链接编号。</p>
      </details>
    </div>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { WarningFilled } from '@element-plus/icons-vue'
import { QUALITY_OPTIONS } from '../constants/quality'
import type { QualityRound, RecordingQuality } from '../types'
import { dimensions, highestResolution, isQualityLimited } from '../utils/recordingQuality'

const props = defineProps<{ quality: RecordingQuality }>()
const video = computed(() => props.quality.video)
const limited = computed(() => isQualityLimited(props.quality))
function tierName(tier: string | null) {
  return QUALITY_OPTIONS.find(item => item.value === tier)?.label
}
const selectedTier = computed(() => tierName(props.quality.selected_tier))
const codecNames = { auto: '自动', prefer_h265: '优先 H.265', h264_only: '仅 H.264' }
const codecs = ['h264', 'h265'] as const
type Codec = typeof codecs[number]
const codecLabels = { h264: 'H.264', h265: 'H.265' }
const diagnostics = computed(() => props.quality.diagnostics)
function markRound(round: QualityRound, codec: Codec) {
  if (codec === 'h265' && props.quality.video_codec === 'h264_only') return false
  const offers = round.codec_resolutions
  if (typeof offers[codec] !== 'object') return false
  // Older rounds only identify the selected stream. Never infer missing
  // metadata for the other codec from the measured recording size.
  return offers[`${codec}_origin_unmarked`] ??
    (round.selected_tier === 'ORIGIN' && round.resolution === null &&
      round.codec === (codec === 'h265' ? 'hevc' : 'h264'))
}
const markedRounds = computed(() =>
  codecs.filter(codec => diagnostics.value?.rounds.some(round => markRound(round, codec))))
const markedCodecs = computed(() => markedRounds.value.map(codec => codecLabels[codec]).join(' 和 '))
const summaryMarks = computed(() => {
  const offers = props.quality.codec_resolutions
  return codecs.filter(codec => typeof offers?.[codec] === 'object' &&
    !(codec === 'h265' && props.quality.video_codec === 'h264_only') &&
    (offers[`${codec}_origin_unmarked`] ?? markedRounds.value.includes(codec)))
})
const selectedRound = computed(() => {
  const data = diagnostics.value
  return data?.rounds[data.selected_round - 1]
})
const detailsOpen = ref(false)
function openDetails() {
  if (selectedRound.value) detailsOpen.value = true
}

const cacheAction = computed(() => {
  if (diagnostics.value?.cache_updated) return '已将选中会话写入缓存'
  if (selectedRound.value?.session_source === '复用新缓存') return '采用了其他任务更新的会话'
  return '本次复查未改写会话缓存'
})

function roundCodec(round: QualityRound) {
  return round.codec === 'hevc' ? 'H.265' : round.codec === 'h264' ? 'H.264' : '编码未知'
}

function roundDescription(round: QualityRound) {
  if (!round.stream_id) return round.outcome
  const size = round.resolution ? dimensions(round.resolution) : '分辨率未知'
  return [size, round.reason, round.outcome === '首次获取' ? '' : round.outcome].filter(Boolean).join(' · ')
}
</script>

<style scoped>
.quality-badges {
  display: inline-flex;
  gap: 5px;
  cursor: help;
  border-radius: var(--radius-xs);
}

.quality-badges:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.quality-badges[role="button"] { cursor: pointer; }

.quality-badge {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  padding: 2px 6px;
  border-radius: var(--radius-xs);
  color: var(--color-text-secondary);
  background: var(--color-bg);
  font-size: 11px;
  font-weight: 500;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.tier {
  color: #075cab;
  background: var(--color-primary-light);
  font-weight: 600;
}

.resolution {
  color: var(--color-text);
  font-weight: 600;
}

.limited {
  background: var(--color-warning-light);
  color: #a34e00;
}

.quality-details {
  display: grid;
  grid-template-columns: 1fr auto;
  gap: 2px 20px;
  line-height: 18px;
}
.quality-details + .quality-details {
  margin-top: 6px;
  padding-top: 6px;
  border-top: 1px solid rgb(255 255 255 / 16%);
}
.quality-details dt { color: #d5d5d8; }
.quality-details dd {
  text-align: right;
  font-variant-numeric: tabular-nums;
}
.origin-mark {
  margin-left: 1px;
  font-size: 0.85em;
  line-height: 0;
  vertical-align: super;
}
.quality-details .origin-hint {
  grid-column: 1 / -1;
  text-align: left;
  color: #d5d5d8;
  font-size: 11px;
}
.quality-note { margin-top: 6px; color: #ffd08b; }

.quality-action {
  display: flex;
  align-items: center;
  justify-content: space-between;
  width: calc(100% + 28px);
  margin: 10px -14px -1px;
  padding: 9px 16px 10px 14px;
  border: 0;
  border-top: 1px solid rgb(255 255 255 / 16%);
  border-radius: 0 0 7px 7px;
  color: inherit;
  background: rgb(255 255 255 / 6%);
  font: inherit;
  cursor: pointer;
}
.quality-action::after {
  content: '';
  width: 6px;
  height: 6px;
  border: solid currentColor;
  border-width: 1.5px 1.5px 0 0;
  transform: rotate(45deg);
}
.quality-action:hover, .quality-action:focus-visible { background: rgb(255 255 255 / 16%); }
.quality-action:focus-visible { outline: 1px solid white; outline-offset: -3px; }

.quality-history {
  --muted: #63646a;
  --rule: #e2e3e6;
  max-height: calc(100dvh - 88px);
  overflow: auto;
  padding: 0 22px 6px;
  color: var(--color-text);
  font-size: 13px;
  line-height: 1.55;
  font-variant-numeric: tabular-nums;
  user-select: text;
  scrollbar-width: thin;
}
.recording-properties {
  display: grid;
  grid-template-columns: auto 1fr auto minmax(84px, auto);
  gap: 7px 16px;
  align-items: baseline;
}
.recording-properties dt, .unavailable { color: var(--muted); }
.measured { display: flex; flex-wrap: wrap; gap: 0 14px; }
.quality-history strong { font-weight: 600; }
.resolution-warning { margin-top: 8px; color: #955000; }

.quality-comparison {
  width: 100%;
  margin-top: 18px;
  border-collapse: collapse;
  text-align: left;
  font-size: inherit;
}
.quality-comparison :is(th, td) {
  padding: 8px;
  border-bottom: 1px solid var(--rule);
  text-align: inherit;
  font-weight: inherit;
}
.quality-comparison tr > :first-child { padding-left: 11px; }
.quality-comparison tr > :last-child { padding-right: 11px; text-align: right; white-space: nowrap; }
.quality-comparison th { word-break: keep-all; }
.quality-comparison thead {
  color: #55565c;
  background: #f4f4f6;
  border-top: 1px solid var(--rule);
  font-size: 12px;
}
.quality-comparison .chosen { font-weight: 600; }
.quality-comparison .unavailable { font-weight: 400; }
.failed { color: #ad352c; }
.decision {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 12px;
  justify-content: space-between;
  margin: 12px 0 18px;
}
.decision strong { margin-right: 12px; }
.decision span { color: var(--muted); }
.origin-note {
  flex-basis: 100%;
  font-size: 12px;
  color: var(--muted);
}
.requests { border-top: 1px solid var(--rule); }
.requests summary {
  padding: 11px 0;
  cursor: pointer;
  user-select: none;
}
.requests summary::marker { color: var(--muted); font-size: 11px; }
.requests summary:hover { text-decoration: underline; text-underline-offset: 3px; }
.request {
  padding: 7px 0;
  border-bottom: 1px solid var(--rule);
}
.request:first-of-type { padding-top: 0; }
.request header {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 3px 12px;
  font-size: 12px;
  color: var(--muted);
}
.request header strong, .explanation { color: var(--color-text); }
.http { margin-left: auto; white-space: nowrap; }
.ids {
  display: grid;
  grid-template-columns: 1fr 1fr 1.15fr;
  margin-top: 3px;
  font-size: 12px;
  color: var(--muted);
}
.ids span:last-child { text-align: right; }
.ids code {
  color: #37383b;
  font-family: Consolas, monospace;
  overflow-wrap: anywhere;
  user-select: all;
}
.legend {
  font-size: 12px;
  color: var(--muted);
  margin: 6px 0 10px;
}
@media (max-width: 530px) {
  .quality-history { padding-inline: 14px; }
  .recording-properties { grid-template-columns: auto 1fr; gap: 4px 12px; }
  .quality-comparison { font-size: 12px; }
  .quality-comparison tr > :is(th, td) { padding: 7px 3px; }
  .quality-comparison tr > :first-child { white-space: nowrap; }
  .explanation { order: 1; width: 100%; }
  .ids { grid-template-columns: 1fr 1fr; gap: 3px; }
  .ids span:last-child { grid-column: span 2; text-align: left; }
}
@media (max-width: 400px) {
  .quality-history { padding-inline: 10px; }
  .quality-comparison tr > :first-child { padding-left: 2px; }
  .quality-comparison tr > :last-child { padding-right: 2px; }
  .quality-comparison td { word-break: keep-all; }
  .quality-comparison .failed { word-break: normal; }
}
@media (max-height: 620px) {
  .requests[open] .request { padding-block: 5px; }
  .requests[open] .request:first-of-type { padding-top: 0; }
}
</style>

<!-- These two panels are mounted outside the task list by Element Plus. -->
<style>
.el-popper.quality-popover.is-dark {
  padding: 10px 14px 0;
  border-radius: 8px;
  box-shadow: 0 3px 12px rgb(0 0 0 / 15%);
}
.quality-popover .quality-details:last-child,
.quality-popover .quality-note:last-child { margin-bottom: 10px; }
.el-overlay.quality-overlay { background: rgb(20 22 26 / 28%); }
.el-dialog.quality-sheet {
  padding: 0;
  border-radius: 10px !important;
  box-shadow: 0 8px 32px rgb(0 0 0 / 16%), 0 0 0 1px rgb(0 0 0 / 7%) !important;
}
.quality-sheet .el-dialog__header { padding: 19px 54px 16px 22px !important; }
.quality-sheet .el-dialog__body { padding: 0 !important; }
.quality-sheet .el-dialog__headerbtn { top: 7px; right: 6px; }
.quality-sheet .el-dialog__headerbtn .el-dialog__close { color: #64666a; }
.quality-sheet .el-dialog__headerbtn:hover .el-dialog__close { color: black; }
</style>
