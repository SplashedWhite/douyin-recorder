import type { RecordingQuality, Resolution } from '../types'

export function dimensions(size: Resolution): string {
  return `${size.width}×${size.height}`
}

export function highestResolution(quality: Pick<RecordingQuality, 'codec_resolutions' | 'video_codec'>, codec: 'h264' | 'h265'): string {
  const result = quality.codec_resolutions?.[codec]
  if (!result) return '未记录'
  if (codec === 'h265' && quality.video_codec === 'h264_only') return '仅 H.264 模式'
  if (result === 'not_provided') return '未提供'
  if (result === 'unknown') return '未知'
  return dimensions(result.known)
}

// Use the same short-side boundary as the original-quality recheck, but
// compare against the video FFmpeg actually wrote, in either orientation.
export function isQualityLimited(quality: RecordingQuality | null | undefined): boolean {
  if (quality?.requested_quality !== 'ORIGIN' || !quality.source || !quality.video) return false
  const actual = quality.video.resolution
  return Math.min(quality.source.width, quality.source.height) > 720 &&
    Math.min(actual.width, actual.height) <= 720
}

export function qualityWarning(name: string, quality: RecordingQuality | null): string | null {
  if (!quality?.source || !quality.video || !isQualityLimited(quality)) return null
  const { codec, resolution } = quality.video
  return `${name} 的推流标注为 ${dimensions(quality.source)}，尝试获取画质 ${quality.attempts} 次后，正在以 ${dimensions(resolution)}（${codec}）录制。`
}
