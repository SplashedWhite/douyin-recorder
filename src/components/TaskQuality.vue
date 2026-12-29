<template>
  <el-tooltip placement="top" :trigger="['hover', 'focus']" :show-after="200">
    <template #content>
      <dl class="quality-details" aria-label="画质档位与偏好">
        <dt>画质偏好</dt><dd>{{ tierName(quality.requested_quality) ?? '未知' }}</dd>
        <dt>本次获取的最高档位</dt><dd>{{ tierName(quality.highest_tier) ?? '未记录' }}</dd>
        <dt>实际选用档位</dt><dd>{{ selectedTier ?? '未记录' }}</dd>
        <dt>编码偏好</dt><dd>{{ codecNames[quality.video_codec] }}</dd>
      </dl>
      <dl class="quality-details" aria-label="抖音接口返回的画质">
        <dt>主播推流（接口标注）</dt><dd>{{ quality.source ? dimensions(quality.source) : '未提供' }}</dd>
        <dt>H.264 最高分辨率</dt><dd>{{ highestResolution(quality, 'h264') }}</dd>
        <dt>H.265 最高分辨率</dt><dd>{{ highestResolution(quality, 'h265') }}</dd>
        <dt>画质获取次数</dt><dd>{{ quality.attempts }} 次</dd>
      </dl>
      <dl class="quality-details" aria-label="实际录制参数">
        <dt>实际录制分辨率</dt><dd>{{ video ? dimensions(video.resolution) : '未检测到' }}</dd>
        <dt>视频编码</dt><dd>{{ video?.codec ?? '未检测到' }}</dd>
        <dt>开录时帧率</dt><dd>{{ video?.fps ? `${video.fps} FPS` : '未知' }}</dd>
      </dl>
      <div v-if="limited" class="quality-note">实际录制的分辨率低于主播推流标注。</div>
    </template>
    <span class="quality-badges" tabindex="0">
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
</template>

<script setup lang="ts">
import { computed } from 'vue'
import { WarningFilled } from '@element-plus/icons-vue'
import { QUALITY_OPTIONS } from '../constants/quality'
import type { RecordingQuality } from '../types'
import { dimensions, highestResolution, isQualityLimited } from '../utils/recordingQuality'

const props = defineProps<{ quality: RecordingQuality }>()
const video = computed(() => props.quality.video)
const limited = computed(() => isQualityLimited(props.quality))
function tierName(tier: string | null) {
  return QUALITY_OPTIONS.find(item => item.value === tier)?.label
}
const selectedTier = computed(() => tierName(props.quality.selected_tier))
const codecNames = { auto: '自动', prefer_h265: '优先 H.265', h264_only: '仅 H.264' }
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
  gap: 2px 16px;
  padding: 2px 0;
  line-height: 18px;
}

.quality-details + .quality-details {
  margin-top: 5px;
  padding-top: 7px;
  border-top: 1px solid rgba(255, 255, 255, 0.2);
}

.quality-details dt {
  color: #d5d5da;
}

.quality-details dd {
  text-align: right;
  font-variant-numeric: tabular-nums;
}

.quality-note {
  margin-top: 4px;
  color: #ffd08b;
}
</style>
