export type AutoMonitorMode = 'window' | 'continuous'

export interface LiveRoom {
  id: number
  snapshot_revision: number
  platform: string
  room_id: string
  anchor_name: string
  recording_folder: string | null
  room_title: string
  cover_url: string
  avatar_url: string
  is_live: boolean
  last_live_check_at: string | null
  created_at: string
  auto_record_enabled: boolean
  auto_monitor_mode: AutoMonitorMode
  auto_record_retry_at: string | null
  auto_record_error: string | null
  auto_record_revision: number
  auto_record_daily_time: string | null
  auto_record_until: string | null
  last_schedule_trigger_date: string | null
}

export interface Resolution {
  width: number
  height: number
}

export type AdvertisedResolution = 'not_provided' | 'unknown' | { known: Resolution }

export interface CodecResolutions {
  h264: AdvertisedResolution
  h265: AdvertisedResolution
  h264_origin_unmarked?: boolean
  h265_origin_unmarked?: boolean
}

export interface QualityRound {
  request_id: string
  session_id: string | null
  session_source: string
  session_created_at: string | null
  stream_id: string | null
  http_status: number | null
  session_http_status: number | null
  elapsed_ms: number
  codec_resolutions: CodecResolutions
  selected_tier: string | null
  codec: string | null
  resolution: Resolution | null
  reason: string
  outcome: string
}

export interface QualityDiagnostics {
  rounds: QualityRound[]
  selected_round: number
  elapsed_ms: number
  cache_updated: boolean
  stop_reason: string
}

export interface RecordingQuality {
  requested_quality: string
  selected_tier: string | null
  highest_tier: string | null
  video_codec: AppSettings['video_codec']
  codec_resolutions: CodecResolutions | null
  source: Resolution | null
  attempts: number
  diagnostics?: QualityDiagnostics | null
  video: { resolution: Resolution; codec: string; fps: number | null } | null
}

export interface RecordTask {
  id: number
  snapshot_revision: number
  room_id: number
  status: 'waiting' | 'recording' | 'finalizing' | 'completed' | 'interrupted' | 'failed'
  conversion_state: RecordSegment['conversion_state']
  conversion_error: string | null
  start_time: string
  end_time: string | null
  file_path: string | null
  file_size: number | null
  trigger: 'manual' | 'auto'
  recovery_from_task_id: number | null
  recording_quality: RecordingQuality | null
  segment_output: { file_prefix: string; output_pattern: string; manifest_path: string; duration_secs: number } | null
  segments: RecordSegment[]
}

export interface RecordSegment {
  id: number
  task_id: number
  segment_index: number
  file_path: string
  file_size: number
  start_time: string
  end_time: string | null
  status: RecordTask['status']
  conversion_state: 'idle' | 'queued' | 'converting' | 'failed'
  conversion_error: string | null
  deleted: boolean
}

export interface AppSettings {
  close_behavior: 'exit' | 'tray'
  proxy: string
  quality: string
  video_codec: 'auto' | 'prefer_h265' | 'h264_only'
  recordings_dir: string
  organize_recordings_by_anchor: boolean
  db_path: string
  auto_convert_mp4: boolean
  segment_recording_enabled: boolean
  segment_duration_minutes: number
  ffmpeg_reconnect_enabled: boolean
  recording_recovery_enabled: boolean
  recording_recovery_timeout_secs: number
  ffmpeg_rw_timeout_secs: number
  ffmpeg_reconnect_max_retries: number
  ffmpeg_reconnect_delay_max_secs: number
  ffmpeg_reconnect_delay_total_max_secs: number
  time_format_24h: boolean
  time_display_mode: string
  auto_check_interval_secs: number
  auto_monitor_window_hours: number
  auto_disable_after_record: boolean
  notify_updates: boolean
  launch_on_startup: boolean
  log_max_size_mib: number
  log_backup_count: number
  api_log_enabled: boolean
  api_raw_log_enabled: boolean
  api_log_max_size_mib: number
  api_log_backup_count: number
}

export interface LifecycleStatus {
  exiting: boolean
  revision: number
  message: string | null
}

export interface RecordingRecovery {
  recovery_id: number
  room_id: number
  from_task_id: number
  media_received: boolean
  task_id: number
  trigger: 'manual' | 'auto'
  phase: 'confirming' | 'waiting' | 'starting' | 'recording' | 'stable' | 'offline' | 'exhausted' | 'failed' | 'cancelled'
  attempts: number
  next_attempt_at: string | null
  deadline: string
  last_error: string | null
  revision: number
}

export interface RecordingLogInfo {
  directory: string
  last_error: string | null
  api_last_error: string | null
  raw_last_error: string | null
}

export interface UpdateInfo {
  current_version: string
  latest_version: string
  release_url: string
}

export interface RecordingStatusChanged {
  task: RecordTask
  room: LiveRoom | null
  reason: 'finalizing' | 'manual_stop' | 'stream_ended' | 'interrupted' | 'failed' | 'auto_started' | 'conversion_started' | 'conversion_finished' | 'recovery_started' | 'quality_detected'
  message: string | null
}

export interface RoomAutoRecordingChanged {
  room: LiveRoom
  reason: 'enabled' | 'disabled' | 'scheduled' | 'schedule_cancelled' | 'schedule_triggered' | 'window_expired' | 'paused' | 'backoff' | 'configured' | 'state_changed'
  message: string | null
}
