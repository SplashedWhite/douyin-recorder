use crate::parser::{CodecResolutions, LiveInfo, QualityDiagnostics, Resolution};
use crate::settings::{normalize_quality, VideoCodecPreference};
use crate::{emit_recording_event, recording_log, AppHandle, AppState};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::Manager;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecordingQuality {
    pub requested_quality: String,
    pub selected_tier: Option<String>,
    pub highest_tier: Option<String>,
    pub video_codec: VideoCodecPreference,
    // Absent in older history entries, including those with measured video.
    pub codec_resolutions: Option<CodecResolutions>,
    pub source: Option<Resolution>,
    pub attempts: usize,
    pub(crate) diagnostics: Option<QualityDiagnostics>,
    pub video: Option<VideoStream>,
}

impl RecordingQuality {
    // Snapshot the preferences used for selection, even if the settings are
    // changed while the room request or FFmpeg startup is still in flight.
    pub fn new(info: &LiveInfo) -> Self {
        Self {
            requested_quality: normalize_quality(&info.requested_quality).to_owned(),
            selected_tier: info.stream_quality.selected_tier().map(str::to_owned),
            highest_tier: info.stream_quality.highest_tier.map(str::to_owned),
            video_codec: info.video_codec,
            codec_resolutions: Some(info.stream_quality.codec_resolutions),
            source: info.stream_quality.source,
            attempts: 1 + info.quality_rechecks,
            diagnostics: info.diagnostics.clone(),
            video: None,
        }
    }

    pub fn publish(self, app: &AppHandle, task_id: i64) {
        let state = app.state::<AppState>();
        let Ok(db) = state.db.lock() else { return };
        let Ok(mut task) = db.get_task(task_id) else {
            return;
        };
        if let Err(error) = db.save_recording_quality(task_id, &self) {
            recording_log::event(
                "WARN",
                "recording_quality_save_failed",
                Some(task_id),
                Some(task.room_id),
                json!({"error": error.to_string()}),
            );
        }
        task.recording_quality = Some(self);
        emit_recording_event(app, task, None, "quality_detected", None);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct VideoStream {
    pub codec: String,
    pub resolution: Resolution,
    pub fps: Option<f64>,
}

impl VideoStream {
    // Parse FFmpeg's output stream description, never an input URL, a codec
    // tag such as 0x0007, a mapping line, or the API's advertised dimensions.
    pub fn parse(line: &str) -> Option<Self> {
        let (_, video) = line.strip_prefix("  Stream #0:")?.split_once(": Video: ")?;
        let codec = match video.split_ascii_whitespace().next()?.trim_end_matches(',') {
            "h264" => "H.264",
            "hevc" => "H.265",
            name if !name.is_empty()
                && name.len() <= 24
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                name
            }
            _ => return None,
        };
        let mut fields = video.split(',').skip(1).map(str::trim);
        let resolution = fields.find_map(|field| {
            let (width, height) = field.split_ascii_whitespace().next()?.split_once('x')?;
            Resolution::new(width.parse().ok()?, height.parse().ok()?)
        })?;
        let fps = fields.find_map(|field| {
            field
                .strip_suffix(" fps")?
                .parse::<f64>()
                .ok()
                .filter(|fps| fps.is_finite() && *fps > 0.0)
        });
        Some(Self {
            codec: codec.into(),
            resolution,
            fps,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_snapshots_do_not_treat_the_preference_as_a_recorded_tier() {
        let old = json!({"requested_quality":"ORIGIN", "video_codec":"auto",
            "source":null, "attempts":1, "video":null});
        let quality: RecordingQuality = serde_json::from_value(old).unwrap();
        assert_eq!(quality.selected_tier, None);
        assert_eq!(quality.highest_tier, None);
        assert!(quality.codec_resolutions.is_none());
        assert!(quality.diagnostics.is_none());
    }

    #[test]
    fn missing_dimensions_or_fps_do_not_become_fictitious_measurements() {
        for line in [
            "  Stream #0:0: Video: h264 (avc1 / 0x31637661), 0x0007, 30 fps",
            "  Stream #0:0: Video: hevc (Main), yuv420p, 0x720, 1k tbn",
            "  Stream #0:0: Audio: aac, 48000 Hz",
            "    title : Video: hevc, 1440x1080, 60 fps",
        ] {
            assert!(VideoStream::parse(line).is_none());
        }
        let video =
            VideoStream::parse("  Stream #0:0: Video: h264, yuv420p, 960x720, 25 tbr").unwrap();
        assert_eq!(video.codec, "H.264");
        assert_eq!(video.fps, None);
    }
}
