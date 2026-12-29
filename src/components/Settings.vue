<template>
  <el-dialog v-model="visible" title="设置" width="460" :show-close="!migrating" :close-on-click-modal="!migrating" :close-on-press-escape="!migrating" @open="onOpen">
    <div class="settings-body">
      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">点击关闭按钮时</span>
        </div>
        <el-select v-model="form.close_behavior" size="large" style="width: 100%">
          <el-option label="直接退出程序" value="exit" />
          <el-option label="关闭到系统托盘" value="tray" />
        </el-select>
        <div class="quality-note">
          关闭到托盘后继续录制和监控，点击托盘图标恢复窗口。直接退出会先停止录制并保存文件。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">随系统启动</span>
          <span class="section-hint">开机后自动在后台运行</span>
        </div>
        <div class="auto-setting-row">
          <div>
            <div class="auto-setting-label">登录系统后自动启动</div>
            <div v-if="autostartAvailable === false" class="auto-setting-hint">开发模式不修改系统自启动，已保留原有设置。请使用正式构建测试此功能。</div>
            <div v-else-if="autostartAvailable === null" class="auto-setting-hint">{{ autostartCapabilityError || '正在读取自启动可用状态…' }}</div>
            <div v-else class="auto-setting-hint">默认关闭；开启后，登录系统时自动在后台运行，可随时关闭。</div>
          </div>
          <el-switch v-model="form.launch_on_startup" :disabled="autostartAvailable !== true" aria-label="随系统启动" />
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">抖音 HTTP 代理</span>
          <span class="section-hint">留空直连，忽略系统代理</span>
        </div>
        <el-input
          v-model="form.proxy"
          placeholder="http://127.0.0.1:7890"
          clearable
          size="large"
        />
        <div class="quality-note">
          仅用于直播间查询、自动监控和录制。GitHub 更新检查始终跟随系统代理设置。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">画质偏好</span>
        </div>
        <el-select v-model="form.quality" size="large" style="width: 100%">
          <el-option v-for="option in QUALITY_OPTIONS" :key="option.value" :label="option.label" :value="option.value" />
        </el-select>
        <div class="quality-note">
          优先录制所选画质，不可用时自动选择其他档位。实际清晰度由直播间提供。
        </div>
        <div v-if="form.quality === 'ORIGIN'" class="quality-note">
          主播推流高于 720p、可用画质仍不超过 720p 时，开录前最多再查 2 次，共等待最多 3 秒。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">视频编码偏好</span>
        </div>
        <el-select v-model="form.video_codec" aria-label="视频编码偏好" size="large" style="width: 100%">
          <el-option label="自动" value="auto" />
          <el-option label="优先 H.265" value="prefer_h265" />
          <el-option label="仅 H.264" value="h264_only" />
        </el-select>
        <div v-if="form.video_codec === 'h264_only'" class="quality-note">
          只录制标明为 H.264 的视频流。可能降低分辨率，找不到符合条件的流时不会开录。
        </div>
        <div v-else class="quality-note">
          在所选画质下优先选分辨率更高的流，分辨率相同时优先 {{ form.video_codec === 'prefer_h265' ? 'H.265' : 'H.264' }}。播放 H.265 录像需支持 HEVC，转为 MP4 也会保留原编码。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">自动录制</span>
          <span class="section-hint">只对房间中已开启自动录制的项目生效</span>
        </div>
        <div class="auto-settings-panel">
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">开播检测间隔</div>
              <div class="auto-setting-hint">建议保持 60 秒或更长，降低请求频率</div>
            </div>
            <div class="number-setting">
              <el-input-number
                v-model="form.auto_check_interval_secs"
                :min="10"
                :max="3600"
                :step="10"
                controls-position="right"
              />
              <span>秒</span>
            </div>
          </div>
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">单次监控窗口</div>
              <div class="auto-setting-hint">仅限时监控：到期仍未开播时自动停止请求</div>
            </div>
            <div class="number-setting">
              <el-input-number
                v-model="form.auto_monitor_window_hours"
                :min="1"
                :max="24"
                :step="1"
                controls-position="right"
              />
              <span>小时</span>
            </div>
          </div>
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">自动录完一场后</div>
              <div class="auto-setting-hint">仅限时监控：影响由自动检测启动的录制</div>
            </div>
            <el-select v-model="form.auto_disable_after_record" style="width: 164px; flex-shrink: 0">
              <el-option label="关闭自动录制" :value="true" />
              <el-option label="重新开始一个窗口" :value="false" />
            </el-select>
          </div>
        </div>
        <div class="auto-settings-note">
          各房间可在“录制设置”中选择监控方式。持续监控不受窗口时长和录后选项影响；录制期间不会轮询。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">录制网络与重连</span>
        </div>
        <div class="auto-settings-panel">
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">网络读写超时</div>
              <div class="auto-setting-hint">连接没有响应时的等待时间，默认 20 秒</div>
            </div>
            <div class="number-setting">
              <el-input-number v-model="form.ffmpeg_rw_timeout_secs" aria-label="网络读写超时" :min="1" :max="3600" :precision="0" :step="1" controls-position="right" />
              <span>秒</span>
            </div>
          </div>
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">断线重连</div>
              <div class="auto-setting-hint">默认关闭，可按需开启，在短暂网络故障时尝试继续接收直播流</div>
            </div>
            <el-switch v-model="form.ffmpeg_reconnect_enabled" aria-label="断线重连" />
          </div>
          <template v-if="form.ffmpeg_reconnect_enabled">
            <div class="auto-setting-row">
              <div>
                <div class="auto-setting-label">重连次数限制</div>
                <div class="auto-setting-hint">一轮连接重试的次数限制，默认 5 次</div>
              </div>
              <div class="number-setting">
                <el-input-number v-model="form.ffmpeg_reconnect_max_retries" aria-label="重连次数限制" :min="1" :max="100" :precision="0" :step="1" controls-position="right" />
                <span>次</span>
              </div>
            </div>
            <div class="auto-setting-row">
              <div>
                <div class="auto-setting-label">单次重连等待阈值</div>
                <div class="auto-setting-hint">重试间隔逐步增加，超过阈值时放弃</div>
              </div>
              <div class="number-setting">
                <el-input-number v-model="form.ffmpeg_reconnect_delay_max_secs" aria-label="单次重连等待阈值" :min="1" :max="3600" :precision="0" :step="1" controls-position="right" />
                <span>秒</span>
              </div>
            </div>
            <div class="auto-setting-row">
              <div>
                <div class="auto-setting-label">累计重连等待阈值</div>
                <div class="auto-setting-hint">累计的重试间隔超过阈值时放弃</div>
              </div>
              <div class="number-setting">
                <el-input-number v-model="form.ffmpeg_reconnect_delay_total_max_secs" aria-label="累计重连等待阈值" :min="1" :max="3600" :precision="0" :step="1" controls-position="right" />
                <span>秒</span>
              </div>
            </div>
          </template>
        </div>
        <div class="quality-note">保存后对新启动的录制生效，正在录制的任务继续使用原值。重连适用于 HTTP/HTTPS 直播流，无需开启持续监控。</div>
        <div v-if="form.ffmpeg_reconnect_enabled" class="quality-note">累计等待只计算重试间隔，不包含连接和读写耗时，因此不是整个恢复过程的总时限。进程退出后，可由下面的软件断流恢复继续尝试。</div>
      </div>

      <div class="settings-section">
        <div class="section-header"><span class="section-label">软件断流恢复</span></div>
        <div class="auto-settings-panel">
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">软件断流恢复</div>
              <div class="auto-setting-hint">默认关闭。开启后，录制意外退出或进度持续停滞时会复核直播状态，仍在直播则获取新地址续录。</div>
            </div>
            <el-switch v-model="form.recording_recovery_enabled" aria-label="软件断流恢复" />
          </div>
          <div v-if="form.recording_recovery_enabled" class="auto-setting-row">
            <div>
              <div class="auto-setting-label">最长恢复时间</div>
              <div class="auto-setting-hint">包含查询和等待，默认 120 秒；保存后用于下一轮恢复</div>
            </div>
            <div class="number-setting">
              <el-input-number v-model="form.recording_recovery_timeout_secs" aria-label="最长恢复时间" :min="10" :max="3600" :precision="0" :step="1" controls-position="right" />
              <span>秒</span>
            </div>
          </div>
        </div>
        <div class="quality-note">媒体时间和文件大小同时停止增长 60 秒后提醒。仅开启恢复时才会在停滞至少 120 秒后停止旧进程并尝试续录，等待时间会随网络超时和重连设置延长。</div>
        <div class="quality-note">恢复会创建新文件，历史记录标注“断流恢复”。保存关闭开关后立即取消待恢复流程，已开始的录制继续运行。</div>
        <div class="quality-note">房间的“停止恢复”保留监控和定时配置，稍后可能再次自动录制。重试间隔固定为 3、5、10、20 秒，之后每次 20 秒。</div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">录制保存目录</span>
          <span class="section-hint">留空使用默认目录</span>
        </div>
        <el-input
          v-model="form.recordings_dir"
          placeholder="D:\Recordings"
          clearable
          size="large"
        />
        <div class="auto-setting-row">
          <div class="auto-setting-label">按主播分文件夹</div>
          <el-switch v-model="form.organize_recordings_by_anchor" aria-label="按主播分文件夹" />
        </div>
        <div class="quality-note">首次录制时按主播昵称和直播间编号创建固定文件夹，主播改名后继续使用。仅影响新录制，已有文件保留原位置。</div>
        <div class="quality-note">剩余空间低于 2 GiB 时提醒。低于 512 MiB 时暂停该房间的监控，停止录制并保留已有文件。请释放空间后重新开启监控。</div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">自动转换 MP4</span>
          <span class="section-hint">每段录完后转换；未分段时在整场结束后转换</span>
        </div>
        <el-switch
          v-model="form.auto_convert_mp4"
          active-text="开启"
          inactive-text="关闭"
        />
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">分段录制</span>
          <span class="section-hint">全局生效，适用于所有新开始的录制</span>
        </div>
        <el-switch v-model="form.segment_recording_enabled" active-text="开启" inactive-text="关闭" />
        <div v-if="form.segment_recording_enabled" class="auto-setting-row">
          <span class="auto-setting-label">每段时长</span>
          <div class="number-setting">
            <el-input-number v-model="form.segment_duration_minutes" :min="1" :max="4294967295" :precision="0" :step="1" controls-position="right" />
            <span>分钟</span>
          </div>
        </div>
        <div class="quality-note">每段约为指定时长，文件名自动添加 part001 等序号，每段单独显示一条记录。修改后对新开始的录制生效。</div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">时间格式</span>
          <span class="section-hint">任务列表中的时间显示方式</span>
        </div>
        <div class="time-options">
          <el-select v-model="form.time_display_mode" size="large" style="flex: 1">
            <el-option label="显示实际日期" value="absolute" />
            <el-option label="显示距离现在" value="relative" />
          </el-select>
          <el-select v-model="form.time_format_24h" size="large" style="width: 120px">
            <el-option label="24 小时制" :value="true" />
            <el-option label="12 小时制" :value="false" />
          </el-select>
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">更新提醒</span>
          <span class="section-hint">启动时静默检查 GitHub 最新正式版本</span>
        </div>
        <el-switch
          v-model="form.notify_updates"
          active-text="开启"
          inactive-text="关闭"
        />
        <div class="update-settings-note">
          关闭后不会请求 GitHub，也不会显示更新提示。
        </div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">诊断日志</span>
          <span class="section-hint">自动保存，方便排查录制问题</span>
        </div>
        <div class="auto-settings-panel log-retention">
          <div class="auto-setting-row">
            <span class="auto-setting-label">单个日志大小</span>
            <div class="number-setting">
              <el-input-number v-model="form.log_max_size_mib" aria-label="单个日志大小" :min="1" :max="1024" :precision="0" :step="1" controls-position="right" />
              <span>MiB</span>
            </div>
          </div>
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">历史日志保留份数</div>
              <div class="auto-setting-hint">不含当前正在写入的文件</div>
            </div>
            <div class="number-setting">
              <el-input-number v-model="form.log_backup_count" aria-label="历史日志保留份数" :min="1" :max="100" :precision="0" :step="1" controls-position="right" />
              <span>份</span>
            </div>
          </div>
        </div>
        <div class="quality-note log-budget">录制日志 recorder.log：预计占用约 {{ logBudgetText }}，默认约 25 MiB。保存后生效；调小份数会在后续写入时清理更旧的日志，已有大文件随轮换逐步替换。</div>
        <div class="auto-settings-panel log-retention">
          <div class="auto-setting-row">
            <div>
              <div class="auto-setting-label">记录接口响应</div>
              <div class="auto-setting-hint">保存脱敏响应，按请求编号对照画质获取过程</div>
            </div>
            <el-switch v-model="form.api_log_enabled" aria-label="记录接口响应" @change="onApiLogChange" />
          </div>
          <template v-if="form.api_log_enabled">
            <div class="auto-setting-row">
              <div>
                <div class="auto-setting-label">保存未脱敏的接口日志</div>
                <div class="auto-setting-hint raw-warning">额外保存完整 ttwid、直播地址、签名和原始响应。仅供本机排查，请勿分享。关闭后已有文件仍会保留。</div>
              </div>
              <el-switch v-model="form.api_raw_log_enabled" aria-label="保存未脱敏的接口日志" />
            </div>
            <div class="auto-setting-row">
              <span class="auto-setting-label">单个接口日志大小</span>
              <div class="number-setting">
                <el-input-number v-model="form.api_log_max_size_mib" aria-label="单个接口日志大小" :min="1" :max="1024" :precision="0" :step="1" controls-position="right" />
                <span>MiB</span>
              </div>
            </div>
            <div class="auto-setting-row">
              <div>
                <div class="auto-setting-label">接口日志历史保留份数</div>
                <div class="auto-setting-hint">不含当前正在写入的文件，与录制日志分别保留</div>
              </div>
              <div class="number-setting">
                <el-input-number v-model="form.api_log_backup_count" aria-label="接口日志历史保留份数" :min="1" :max="100" :precision="0" :step="1" controls-position="right" />
                <span>份</span>
              </div>
            </div>
          </template>
        </div>
        <div class="quality-note log-budget">接口响应保存至 douyin-api.log，成功和失败都会记录，凭证会隐藏。保存设置后生效，不增加请求；关闭后保留已有文件。</div>
        <div v-if="form.api_log_enabled" class="quality-note log-budget">接口日志预计占用约 {{ apiLogBudgetText }}，默认约 25 MiB。调小份数会在后续写入时清理旧文件；单条完整响应可能超过大小阈值。</div>
        <div v-if="form.api_log_enabled && form.api_raw_log_enabled" class="quality-note log-budget raw-warning">douyin-api-raw.log 单独轮换，按相同设置额外占用约 {{ apiLogBudgetText }}。</div>
        <div v-if="logInfo" class="log-directory">{{ logInfo.directory }}</div>
        <el-button @click="openLogFolder" :loading="openingLogs" :disabled="loadingLogs">打开日志文件夹</el-button>
        <div class="quality-note">反馈前请检查日志内容。请勿分享整个文件夹、douyin-api-raw.log 或其历史文件。</div>
        <div v-if="logInfo?.last_error" class="log-error" role="alert">录制日志最近一次保存失败（部分记录可能缺失）：{{ logInfo.last_error }}</div>
        <div v-if="logInfo?.api_last_error" class="log-error" role="alert">接口日志最近一次保存失败（部分响应可能缺失）：{{ logInfo.api_last_error }}</div>
        <div v-if="logInfo?.raw_last_error" class="log-error" role="alert">未脱敏日志最近一次保存失败（部分响应可能缺失）：{{ logInfo.raw_last_error }}</div>
        <div v-if="logInfoError" class="log-error" role="alert">{{ logInfoError }}</div>
      </div>

      <div class="settings-section">
        <div class="section-header">
          <span class="section-label">数据库位置</span>
          <span class="section-hint">迁移完成后立即生效，原数据库保留</span>
        </div>
        <div class="db-row">
          <el-input
            v-model="migrationTarget"
            placeholder="D:\Data\douyin_recorder.db"
            :disabled="migrating || saving"
            clearable
            size="large"
          />
          <el-button size="large" @click="onMigrate" :loading="migrating" :disabled="!migrationTarget.trim() || saving || hasRunningTasks">
            迁移
          </el-button>
        </div>
        <div class="db-current" v-if="store.settings.db_path">
          当前: {{ store.settings.db_path }}
        </div>
        <div class="db-current hint-warn" v-if="hasRunningTasks">
          请等待录制、收尾和文件转换结束后再迁移数据库。
        </div>
      </div>
    </div>

    <template #footer>
      <div class="footer-row">
        <span class="version-text">v{{ version }}</span>
        <div>
          <el-button @click="visible = false" :disabled="migrating">取消</el-button>
          <el-button type="primary" @click="onSave" :loading="saving" :disabled="migrating">保存</el-button>
        </div>
      </div>
    </template>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref, reactive } from 'vue'
import { useRecorderStore } from '../stores/recorder'
import { DEFAULT_QUALITY, QUALITY_OPTIONS, normalizeQuality } from '../constants/quality'
import { getVersion } from '@tauri-apps/api/app'
import { invoke } from '@tauri-apps/api/core'
import { openPath } from '@tauri-apps/plugin-opener'
import { ElMessage, ElMessageBox } from 'element-plus'
import type { AppSettings, RecordingLogInfo } from '../types'

const visible = defineModel<boolean>({ default: false })
const store = useRecorderStore()
const autostartAvailable = ref<boolean | null>(null)
const autostartCapabilityError = ref('')
const saving = ref(false)
const migrating = ref(false)
const migrationTarget = ref('')
const hasRunningTasks = computed(() => store.tasks.some(task =>
  task.status === 'recording' || task.status === 'finalizing' || ['queued', 'converting'].includes(task.conversion_state)
  || task.segments?.some(segment => ['queued', 'converting'].includes(segment.conversion_state))
) || Object.values(store.recoveries || {}).some(status => ['confirming', 'waiting', 'starting'].includes(status.phase)))
const version = ref('')
const logInfo = ref<RecordingLogInfo | null>(null)
const logInfoError = ref('')
const loadingLogs = ref(false)
const openingLogs = ref(false)

async function refreshLogInfo(): Promise<RecordingLogInfo | null> {
  loadingLogs.value = true
  logInfoError.value = ''
  try {
    logInfo.value = await invoke<RecordingLogInfo>('get_recording_log_info')
    return logInfo.value
  } catch (error) {
    logInfo.value = null
    logInfoError.value = `无法读取日志信息：${error}`
    return null
  } finally {
    loadingLogs.value = false
  }
}

async function openLogFolder() {
  if (openingLogs.value) return
  openingLogs.value = true
  try {
    const info = await refreshLogInfo()
    if (info) await openPath(info.directory)
  } catch (error) {
    logInfoError.value = `无法打开日志文件夹：${error}`
  } finally {
    openingLogs.value = false
  }
}

getVersion().then(v => { version.value = v })

const form = reactive({
  close_behavior: 'exit' as AppSettings['close_behavior'],
  proxy: '',
  quality: DEFAULT_QUALITY,
  video_codec: 'auto' as AppSettings['video_codec'],
  recordings_dir: '',
  organize_recordings_by_anchor: false,
  auto_convert_mp4: false,
  segment_recording_enabled: false,
  segment_duration_minutes: 60,
  ffmpeg_reconnect_enabled: false,
  recording_recovery_enabled: false,
  recording_recovery_timeout_secs: 120,
  ffmpeg_rw_timeout_secs: 20,
  ffmpeg_reconnect_max_retries: 5,
  ffmpeg_reconnect_delay_max_secs: 15,
  ffmpeg_reconnect_delay_total_max_secs: 30,
  time_format_24h: true,
  time_display_mode: 'absolute',
  auto_check_interval_secs: 60,
  auto_monitor_window_hours: 6,
  auto_disable_after_record: true,
  notify_updates: true,
  launch_on_startup: false,
  log_max_size_mib: 5,
  log_backup_count: 4,
  api_log_enabled: false,
  api_raw_log_enabled: false,
  api_log_max_size_mib: 5,
  api_log_backup_count: 4,
})

function formatLogBudget(size: number, count: number): string {
  if (!Number.isInteger(size) || size < 1 || !Number.isInteger(count) || count < 1) return '—'
  const total = size * (count + 1)
  return total >= 1024 ? `${(total / 1024).toFixed(2)} GiB` : `${total} MiB`
}

const logBudgetText = computed(() => formatLogBudget(form.log_max_size_mib, form.log_backup_count))
const apiLogBudgetText = computed(() => formatLogBudget(form.api_log_max_size_mib, form.api_log_backup_count))

function onApiLogChange() {
  if (!form.api_log_enabled) form.api_raw_log_enabled = false
}

async function onOpen() {
  void refreshLogInfo()
  form.close_behavior = store.settings.close_behavior ?? 'exit'
  form.proxy = store.settings.proxy
  form.quality = normalizeQuality(store.settings.quality)
  const codec = store.settings.video_codec
  form.video_codec = codec === 'prefer_h265' || codec === 'h264_only' ? codec : 'auto'
  form.recordings_dir = store.settings.recordings_dir || ''
  form.organize_recordings_by_anchor = store.settings.organize_recordings_by_anchor ?? false
  migrationTarget.value = ''
  form.auto_convert_mp4 = store.settings.auto_convert_mp4 ?? false
  form.segment_recording_enabled = store.settings.segment_recording_enabled ?? false
  form.segment_duration_minutes = store.settings.segment_duration_minutes ?? 60
  form.ffmpeg_reconnect_enabled = store.settings.ffmpeg_reconnect_enabled ?? false
  form.recording_recovery_enabled = store.settings.recording_recovery_enabled ?? false
  form.recording_recovery_timeout_secs = store.settings.recording_recovery_timeout_secs ?? 120
  form.ffmpeg_rw_timeout_secs = store.settings.ffmpeg_rw_timeout_secs ?? 20
  form.ffmpeg_reconnect_max_retries = store.settings.ffmpeg_reconnect_max_retries ?? 5
  form.ffmpeg_reconnect_delay_max_secs = store.settings.ffmpeg_reconnect_delay_max_secs ?? 15
  form.ffmpeg_reconnect_delay_total_max_secs = store.settings.ffmpeg_reconnect_delay_total_max_secs ?? 30
  form.time_format_24h = store.settings.time_format_24h ?? true
  form.time_display_mode = store.settings.time_display_mode || 'absolute'
  form.auto_check_interval_secs = store.settings.auto_check_interval_secs ?? 60
  form.auto_monitor_window_hours = store.settings.auto_monitor_window_hours ?? 6
  form.auto_disable_after_record = store.settings.auto_disable_after_record ?? true
  form.notify_updates = store.settings.notify_updates ?? true
  form.launch_on_startup = store.settings.launch_on_startup ?? false
  form.log_max_size_mib = store.settings.log_max_size_mib ?? 5
  form.log_backup_count = store.settings.log_backup_count ?? 4
  form.api_log_enabled = store.settings.api_log_enabled ?? false
  form.api_raw_log_enabled = form.api_log_enabled && (store.settings.api_raw_log_enabled ?? false)
  form.api_log_max_size_mib = store.settings.api_log_max_size_mib ?? 5
  form.api_log_backup_count = store.settings.api_log_backup_count ?? 4
  autostartAvailable.value = null
  autostartCapabilityError.value = ''
  try {
    autostartAvailable.value = await invoke<boolean>('is_autostart_available')
  } catch {
    autostartCapabilityError.value = '无法读取自启动可用状态，暂时不能修改此项。请重新打开设置重试。'
  }
}

async function onMigrate() {
  if (migrating.value || saving.value || hasRunningTasks.value || !migrationTarget.value.trim()) return
  const newPath = migrationTarget.value.trim()
  migrating.value = true
  try {
    await ElMessageBox.confirm(
      '迁移会将当前数据库复制到新位置，完成后立即生效，原数据库保留。确定继续？',
      '迁移数据库',
      { confirmButtonText: '确定', cancelButtonText: '取消', type: 'warning' }
    )
    await store.migrateDb(newPath)
    migrationTarget.value = ''
    ElMessage.success('数据库已迁移并立即生效，原数据库已保留')
  } catch (e: any) {
    if (e !== 'cancel' && e !== 'close') {
      ElMessage.error(`迁移失败: ${e}`)
    }
  } finally {
    migrating.value = false
  }
}

async function onSave() {
  if (!Number.isInteger(form.recording_recovery_timeout_secs) || form.recording_recovery_timeout_secs < 10 || form.recording_recovery_timeout_secs > 3600) {
    ElMessage.error('最长恢复时间必须为 10 到 3600 秒的整数')
    return
  }
  if (migrating.value || saving.value) return
  for (const [label, value, max, unit] of [
    ['网络读写超时', form.ffmpeg_rw_timeout_secs, 3600, '秒'],
    ['重连次数限制', form.ffmpeg_reconnect_max_retries, 100, '次'],
    ['单次重连等待阈值', form.ffmpeg_reconnect_delay_max_secs, 3600, '秒'],
    ['累计重连等待阈值', form.ffmpeg_reconnect_delay_total_max_secs, 3600, '秒'],
  ] as const) {
    if (!Number.isInteger(value) || value < 1 || value > max) {
      ElMessage.error(`${label}必须是 1 到 ${max} ${unit}的整数`)
      return
    }
  }
  if (!Number.isInteger(form.segment_duration_minutes) || form.segment_duration_minutes < 1) {
    ElMessage.error('分段时长必须为正整数分钟')
    return
  }
  if (!Number.isInteger(form.log_max_size_mib) || form.log_max_size_mib < 1 || form.log_max_size_mib > 1024) {
    ElMessage.error('单个日志大小必须是 1 到 1024 MiB 的整数')
    return
  }
  if (!Number.isInteger(form.log_backup_count) || form.log_backup_count < 1 || form.log_backup_count > 100) {
    ElMessage.error('历史日志保留份数必须是 1 到 100 的整数')
    return
  }
  if (!Number.isInteger(form.api_log_max_size_mib) || form.api_log_max_size_mib < 1 || form.api_log_max_size_mib > 1024) {
    ElMessage.error('单个接口日志大小必须是 1 到 1024 MiB 的整数')
    return
  }
  if (!Number.isInteger(form.api_log_backup_count) || form.api_log_backup_count < 1 || form.api_log_backup_count > 100) {
    ElMessage.error('接口日志历史保留份数必须是 1 到 100 的整数')
    return
  }
  saving.value = true
  try {
    await store.saveSettings({
      ...form,
      api_raw_log_enabled: form.api_log_enabled && form.api_raw_log_enabled,
      db_path: store.settings.db_path,
      launch_on_startup: autostartAvailable.value === true
        ? form.launch_on_startup
        : (store.settings.launch_on_startup ?? false),
    })
    ElMessage.success('设置已保存')
    visible.value = false
  } catch (e) {
    ElMessage.error(`保存失败: ${e}`)
  } finally {
    saving.value = false
  }
}
</script>

<style scoped>
.log-budget {
  margin-bottom: 10px;
}

.log-directory {
  margin-bottom: 8px;
  font-size: 12px;
  overflow-wrap: anywhere;
  color: var(--color-text-secondary);
}

.log-error {
  margin-top: 8px;
  font-size: 12px;
  overflow-wrap: anywhere;
  color: var(--color-warning);
}

.settings-body {
  padding: 4px 0;
  max-height: 66vh;
  overflow-y: auto;
  padding-right: 4px;
}

.settings-section {
  margin-bottom: 20px;
}

.settings-section:last-of-type {
  margin-bottom: 0;
}

.section-header {
  display: flex;
  align-items: baseline;
  gap: 8px;
  margin-bottom: 8px;
}

.section-label {
  font-size: 13px;
  font-weight: 600;
  color: var(--color-text);
  letter-spacing: -0.1px;
}

.section-hint {
  font-size: 11px;
  color: var(--color-text-tertiary);
}

.quality-note {
  margin-top: 7px;
  font-size: 11px;
  color: var(--color-text-tertiary);
  line-height: 1.5;
}

.hint-warn {
  color: var(--color-warning);
  font-weight: 500;
}

.db-row {
  display: flex;
  gap: 8px;
}

.db-row .el-input {
  flex: 1;
}

.db-current {
  font-size: 11px;
  color: var(--color-text-tertiary);
  margin-top: 6px;
  font-family: 'SF Mono', 'Menlo', 'Consolas', monospace;
}

.time-options {
  display: flex;
  gap: 8px;
}

.auto-settings-panel {
  border: 1px solid var(--color-border-light);
  border-radius: var(--radius-md);
  overflow: hidden;
}

.auto-setting-row {
  min-height: 66px;
  padding: 11px 12px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 14px;
  border-bottom: 1px solid var(--color-border-light);
}

.auto-setting-row:last-child {
  border-bottom: none;
}

.auto-setting-label {
  font-size: 12px;
  font-weight: 600;
  color: var(--color-text);
}

.auto-setting-hint,
.auto-settings-note,
.update-settings-note {
  font-size: 10px;
  color: var(--color-text-tertiary);
  line-height: 1.5;
}

.auto-settings-note {
  margin-top: 7px;
}

.update-settings-note {
  margin-top: 6px;
}

.number-setting {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
  font-size: 11px;
  color: var(--color-text-secondary);
}

.number-setting :deep(.el-input-number) {
  width: 112px;
}

.footer-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.version-text {
  font-size: 12px;
  color: var(--color-text-tertiary);
}
.auto-setting-hint.raw-warning, .quality-note.raw-warning {
  color: #a34e00;
}
</style>
