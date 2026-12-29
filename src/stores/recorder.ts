import { defineStore } from 'pinia'
import { ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { ElMessage } from 'element-plus'
import { DEFAULT_QUALITY } from '../constants/quality'
import { newerRecovery } from '../utils/recovery'
import { isQualityLimited, qualityWarning } from '../utils/recordingQuality'
import type {
  LiveRoom,
  AutoMonitorMode,
  RecordTask,
  AppSettings,
  UpdateInfo,
  RecordingStatusChanged,
  RoomAutoRecordingChanged,
  RecordingRecovery,
} from '../types'

interface RoomRefreshResult {
  total: number
  eligible: number
  succeeded: number
  failed: number
  skipped: number
}

interface RecordingHealthChanged {
  room_id: number
  task_id: number
  message: string | null
}

export const useRecorderStore = defineStore('recorder', () => {
  const rooms = ref<LiveRoom[]>([])
  const tasks = ref<RecordTask[]>([])
  const recoveries = ref<Record<number, RecordingRecovery>>({})
  const recordingWarnings = ref<Record<number, string>>({})
  const loading = ref(false)
  const isRefreshingAll = ref(false)
  const waitingToRetry = ref(false)
  const unconfirmedRoomIds = ref(new Set<number>())
  const startingRoomIds = ref(new Set<number>())
  const availableUpdate = ref<UpdateInfo | null>(null)
  const settings = ref<AppSettings>({
    close_behavior: 'exit',
    proxy: '',
    quality: DEFAULT_QUALITY,
    video_codec: 'auto',
    recordings_dir: '',
    organize_recordings_by_anchor: false,
    db_path: '',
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
  let unlistenRecordingStatus: UnlistenFn | null = null
  let unlistenHealth: UnlistenFn | null = null
  let unlistenSegments: UnlistenFn | null = null
  let unlistenRecovery: UnlistenFn | null = null
  let unlistenAutoRecordingStatus: UnlistenFn | null = null
  let refreshAllPromise: Promise<RoomRefreshResult> | null = null
  const refreshes = new Map<number, Promise<LiveRoom | null>>()
  // SQLite AUTOINCREMENT IDs are never reused. Ignore even late events for
  // rows explicitly removed during this session, including cascade deletes.
  const deletedRooms = new Set<number>()
  const deletedTasks = new Set<number>()

  function taskDeleted(task: RecordTask) {
    return deletedTasks.has(task.id) || deletedRooms.has(task.room_id)
  }

  function mergeTask(current: RecordTask | undefined, incoming: RecordTask) {
    if (current && current.snapshot_revision > incoming.snapshot_revision) {
      current.recording_quality ??= incoming.recording_quality
      return current
    }
    if (incoming.status !== 'recording') delete recordingWarnings.value[incoming.id]
    incoming.recording_quality ??= current?.recording_quality ?? null
    return incoming
  }

  function upsertTask(task: RecordTask) {
    if (taskDeleted(task)) return false
    const index = tasks.value.findIndex(item => item.id === task.id)
    if (index === -1) {
      tasks.value.unshift(task)
    } else {
      const merged = mergeTask(tasks.value[index], task)
      if (merged !== task) return false
      tasks.value[index] = merged
    }
    return true
  }

  function upsertRoom(room: LiveRoom) {
    if (deletedRooms.has(room.id)) return false
    const index = rooms.value.findIndex(item => item.id === room.id)
    if (index === -1) {
      rooms.value.push(room)
    } else {
      const current = rooms.value[index]
      if (current.snapshot_revision > room.snapshot_revision ||
          current.auto_record_revision > room.auto_record_revision) return false
      if (room.last_live_check_at !== current.last_live_check_at) unconfirmedRoomIds.value.delete(room.id)
      rooms.value[index] = room
    }
    return true
  }

  async function listenRecordingEvents() {
    if (!unlistenHealth) {
      unlistenHealth = await listen<RecordingHealthChanged>('recording-health-changed', ({ payload }) => {
        const { task_id, room_id, message } = payload
        if (!message) {
          delete recordingWarnings.value[task_id]
          return
        }
        if (!tasks.value.some(task => task.id === task_id && task.status === 'recording')) return
        recordingWarnings.value[task_id] = message
        const room = rooms.value.find(item => item.id === room_id)
        ElMessage.warning([room?.anchor_name || room?.room_id, message].filter(Boolean).join(' · '))
      })
    }
    if (!unlistenRecovery) {
      unlistenRecovery = await listen<RecordingRecovery>('recording-recovery-changed', ({ payload }) => {
        const previous = recoveries.value[payload.room_id]
        if (!newerRecovery(previous, payload)) return
        if (payload.media_received && ['recording', 'stable'].includes(payload.phase) &&
          (!previous?.media_received || previous.task_id !== payload.task_id)) {
          ElMessage.success('断流恢复成功，已收到媒体数据，正在保存到新文件')
        }
        recoveries.value[payload.room_id] = payload
        if (['exhausted', 'failed'].includes(payload.phase)) ElMessage.warning(`断流恢复已结束：${payload.last_error || '无法继续录制'}`)
      })
      // Subscribe before the snapshot so a slow response cannot overwrite newer events.
      for (const status of await invoke<RecordingRecovery[]>('get_recording_recoveries')) {
        if (newerRecovery(recoveries.value[status.room_id], status)) recoveries.value[status.room_id] = status
      }
    }
    if (!unlistenSegments) {
      unlistenSegments = await listen<RecordTask>('recording-segments-changed', ({ payload }) => upsertTask(payload))
    }
    if (!unlistenRecordingStatus) {
      unlistenRecordingStatus = await listen<RecordingStatusChanged>('recording-status-changed', ({ payload }) => {
        if (taskDeleted(payload.task)) return
        if (payload.reason === 'quality_detected') {
          const task = payload.task
          const current = tasks.value.find(item => item.id === task.id)
          if (current?.recording_quality) return
          if (current) current.recording_quality = task.recording_quality
          else upsertTask(task)
          if ((current ?? task).status !== 'recording') return
          const previous = task.recovery_from_task_id == null ? null :
            tasks.value.find(item => item.id === task.recovery_from_task_id)
          if (isQualityLimited(previous?.recording_quality)) return
          const room = rooms.value.find(item => item.id === task.room_id)
          const warning = qualityWarning(room?.anchor_name || room?.room_id || `任务 #${task.id}`, task.recording_quality)
          if (warning) ElMessage.warning(warning)
          return
        }
        const accepted = upsertTask(payload.task)
        if (payload.room) upsertRoom(payload.room)
        if (!accepted || !payload.message) return

        if (payload.reason === 'stream_ended' || payload.reason === 'auto_started') {
          ElMessage.success(payload.message)
        } else if (payload.reason === 'interrupted' || payload.reason === 'conversion_finished') {
          ElMessage.warning(payload.message)
        } else if (payload.reason === 'failed') {
          ElMessage.error(payload.message)
        } else if (payload.reason === 'manual_stop' && payload.message.includes('失败')) {
          ElMessage.warning(payload.message)
        }
      })
    }
    if (!unlistenAutoRecordingStatus) {
      unlistenAutoRecordingStatus = await listen<RoomAutoRecordingChanged>('room-auto-recording-changed', ({ payload }) => {
        if (!upsertRoom(payload.room) || !payload.message) return

        if (['enabled', 'scheduled', 'schedule_triggered', 'configured'].includes(payload.reason)) {
          ElMessage.success(payload.message)
        } else if (payload.reason === 'paused' || payload.reason === 'window_expired' || payload.reason === 'backoff') {
          ElMessage.warning(payload.message)
        } else {
          ElMessage.info(payload.message)
        }
      })
    }
  }

  function stopListeningRecordingEvents() {
    unlistenHealth?.()
    unlistenHealth = null
    unlistenRecovery?.()
    unlistenRecovery = null
    unlistenSegments?.()
    unlistenSegments = null
    unlistenRecordingStatus?.()
    unlistenRecordingStatus = null
    unlistenAutoRecordingStatus?.()
    unlistenAutoRecordingStatus = null
  }

  async function loadRooms() {
    try {
      const before = new Set(rooms.value)
      const result = await invoke<LiveRoom[]>('get_rooms')
      const ids = new Set((result || []).map(room => room.id))
      rooms.value = rooms.value.filter(room => ids.has(room.id) || !before.has(room))
      for (const room of result || []) upsertRoom(room)
    } catch (e) {
      console.error('加载房间失败:', e)
    }
  }

  async function addRoom(url: string) {
    loading.value = true
    try {
      const room = await invoke<LiveRoom>('add_room', { url })
      upsertRoom(room)
    } catch (e) {
      console.error('添加房间失败:', e)
      throw e
    } finally {
      loading.value = false
    }
  }

  function refreshRoom(roomId: number): Promise<LiveRoom | null> {
    const pending = refreshes.get(roomId)
    if (pending) return pending
    const checkedAt = rooms.value.find(room => room.id === roomId)?.last_live_check_at
    const request = invoke<LiveRoom>('refresh_room', { roomId })
      .then(updated => {
        // A competing monitor change or recovery can cause the backend to
        // return the previous row without applying the network result.
        return upsertRoom(updated) && updated.last_live_check_at !== checkedAt ? updated : null
      })
      .catch(error => {
        const current = rooms.value.find(room => room.id === roomId)
        if (current && current.last_live_check_at === checkedAt) unconfirmedRoomIds.value.add(roomId)
        throw error
      })
      .finally(() => refreshes.delete(roomId))
    refreshes.set(roomId, request)
    return request
  }

  async function runRefreshBatch(selected: LiveRoom[], total: number): Promise<RoomRefreshResult> {
    const pending = new Map(selected.map(room => [room.id, room.last_live_check_at]))
    let succeeded = 0
    const stillEligible = (id: number) => {
      const room = rooms.value.find(item => item.id === id)
      return room && !room.auto_record_enabled && room.last_live_check_at === pending.get(id)
    }

    // Match the two manual slots in the parser. Do not enqueue the whole list
    // in IPC: a shared failure must pause dispatch, including on startup.
    for (let pass = 0; pass < 2; pass++) {
      const queue = pending.keys()
      let pauseMs = 0
      async function worker() {
        while (!pauseMs) {
          const next = queue.next()
          if (next.done) return
          const id = next.value
          if (!stillEligible(id)) {
            pending.delete(id)
            continue
          }
          try {
            const updated = await refreshRoom(id)
            pending.delete(id)
            if (updated) succeeded++
          } catch (error) {
            const failure = error as { pause_batch_ms?: number }
            pauseMs = Math.max(pauseMs, failure?.pause_batch_ms ?? 0)
          }
        }
      }
      await Promise.all([worker(), worker()])
      for (const id of pending.keys()) {
        if (stillEligible(id)) unconfirmedRoomIds.value.add(id)
        else pending.delete(id)
      }
      if (pass || !pending.size) break
      waitingToRetry.value = true
      await new Promise(resolve => setTimeout(resolve, pauseMs || 2000))
      waitingToRetry.value = false
    }

    const eligible = selected.length
    const failed = pending.size
    return { total, eligible, succeeded, failed, skipped: eligible - succeeded - failed }
  }

  function refreshAllRooms(failedOnly = false): Promise<RoomRefreshResult> {
    if (refreshAllPromise) return refreshAllPromise
    const selected = rooms.value.filter(room =>
      !room.auto_record_enabled && (!failedOnly || unconfirmedRoomIds.value.has(room.id)))
    isRefreshingAll.value = true
    refreshAllPromise = runRefreshBatch(selected, rooms.value.length)
      .finally(() => {
        refreshAllPromise = null
        waitingToRetry.value = false
        isRefreshingAll.value = false
      })
    return refreshAllPromise
  }

  async function setRoomAutoRecord(roomId: number, enabled: boolean): Promise<LiveRoom> {
    const room = await invoke<LiveRoom>('set_room_auto_record', { roomId, enabled })
    upsertRoom(room)
    return room
  }

  async function setRoomAutoSchedule(roomId: number, dailyTime: string | null): Promise<LiveRoom> {
    const room = await invoke<LiveRoom>('set_room_auto_schedule', { roomId, dailyTime })
    upsertRoom(room)
    return room
  }

  async function setRoomAutoConfig(roomId: number, monitorMode: AutoMonitorMode, dailyTime: string | null): Promise<LiveRoom> {
    const room = await invoke<LiveRoom>('set_room_auto_config', { roomId, monitorMode, dailyTime })
    upsertRoom(room)
    return room
  }

  async function deleteRoom(id: number, cascade = false) {
    try {
      await invoke('delete_room', { id, cascade })
      deletedRooms.add(id)
      unconfirmedRoomIds.value.delete(id)
      rooms.value = rooms.value.filter(r => r.id !== id)
      if (cascade) {
        tasks.value = tasks.value.filter(t => t.room_id !== id)
      }
    } catch (e) {
      console.error('删除房间失败:', e)
      throw e
    }
  }

  async function getRoomTaskCount(roomId: number): Promise<number> {
    try {
      return await invoke<number>('get_room_task_count', { roomId })
    } catch (e) {
      console.error('获取任务数失败:', e)
      return 0
    }
  }

  async function loadTasks() {
    try {
      const before = new Set(tasks.value)
      const result = await invoke<RecordTask[]>('get_tasks')
      const current = new Map(tasks.value.map(task => [task.id, task]))
      const rows = (result || []).filter(task => !taskDeleted(task)).map(task => {
        const merged = mergeTask(current.get(task.id), task)
        current.delete(task.id)
        return merged
      })
      // A list read can predate an automatic start or segment event. Keep
      // rows added/replaced during the request even if missing from the reply.
      tasks.value = [...Array.from(current.values()).filter(task => !before.has(task)), ...rows]
    } catch (e) {
      console.error('加载任务失败:', e)
    }
  }

  async function startRecord(roomId: number) {
    if (startingRoomIds.value.has(roomId) || deletedRooms.has(roomId)) return false
    startingRoomIds.value.add(roomId)
    try {
      const task = await invoke<RecordTask>('start_record', { roomId })
      upsertTask(task)
      return tasks.value.some(item => item.id === task.id && item.status === 'recording')
    } catch (e) {
      console.error('开始录制失败:', e)
      await loadTasks()
      throw e
    } finally {
      startingRoomIds.value.delete(roomId)
    }
  }

  async function stopRecord(taskId: number) {
    try {
      const updated = await invoke<RecordTask>('stop_record', { taskId })
      upsertTask(updated)
      return updated
    } catch (e) {
      console.error('停止录制失败:', e)
      throw e
    }
  }

  async function deleteTask(id: number) {
    try {
      await invoke('delete_task', { id })
      deletedTasks.add(id)
      delete recordingWarnings.value[id]
      tasks.value = tasks.value.filter(t => t.id !== id)
    } catch (e) {
      console.error('删除任务失败:', e)
      throw e
    }
  }

  async function convertToMp4(taskId: number): Promise<string> {
    try {
      const mp4Path = await invoke<string>('convert_to_mp4', { taskId })
      await loadTasks()
      return mp4Path
    } catch (e) {
      console.error('转换 MP4 失败:', e)
      throw e
    }
  }

  async function loadSettings() {
    settings.value = await invoke<AppSettings>('get_settings_cmd')
  }

  async function cancelRecovery(roomId: number) {
    const recovery = recoveries.value[roomId]
    if (!recovery) return
    const cancelled = await invoke<boolean>('cancel_recording_recovery', { roomId, recoveryId: recovery.recovery_id })
    if (cancelled) ElMessage.info('已停止本轮恢复，监控和定时设置保留；稍后可能再次自动录制')
  }

  async function convertSegmentToMp4(segmentId: number): Promise<string> {
    return invoke<string>('convert_segment_to_mp4', { segmentId })
  }

  async function deleteSegment(segmentId: number) {
    await invoke('delete_segment', { segmentId })
  }

  async function saveSettings(newSettings: AppSettings) {
    try {
      const updateNotificationsWereEnabled = settings.value.notify_updates
      const savedSettings = await invoke<AppSettings>('save_settings_cmd', { newSettings })
      settings.value = savedSettings
      if (!savedSettings.notify_updates) {
        availableUpdate.value = null
      } else if (!updateNotificationsWereEnabled) {
        void checkForUpdate()
      }
    } catch (e) {
      console.error('保存设置失败:', e)
      throw e
    }
  }

  async function checkForUpdate() {
    if (!settings.value.notify_updates) {
      availableUpdate.value = null
      return
    }

    try {
      const update = await invoke<UpdateInfo | null>('check_for_update')
      availableUpdate.value = settings.value.notify_updates ? update : null
    } catch (e) {
      availableUpdate.value = null
      console.debug('检查更新失败，已静默忽略:', e)
    }
  }

  async function migrateDb(newPath: string): Promise<string> {
    try {
      const result = await invoke<string>('migrate_db_cmd', { newPath })
      settings.value.db_path = result
      return result
    } catch (e) {
      console.error('迁移数据库失败:', e)
      throw e
    }
  }

  return {
    rooms, tasks, recoveries, recordingWarnings, cancelRecovery, loading, isRefreshingAll, settings, availableUpdate,
    startingRoomIds, unconfirmedRoomIds, waitingToRetry,
    listenRecordingEvents, stopListeningRecordingEvents,
    loadRooms, addRoom, refreshRoom, refreshAllRooms, setRoomAutoRecord, setRoomAutoSchedule, setRoomAutoConfig,
    deleteRoom, getRoomTaskCount,
    loadTasks, startRecord, stopRecord, deleteTask, convertToMp4, convertSegmentToMp4, deleteSegment,
    loadSettings, saveSettings, checkForUpdate, migrateDb
  }
})
