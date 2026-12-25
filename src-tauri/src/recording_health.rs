use crate::{
    recording_log, segments::SegmentOutput, AppHandle, AppSettings, AppState, ProtectionStop,
};
use serde_json::json;
use std::{io, path::Path, time::Duration};
use tauri::{Emitter, Manager};
use tokio::time::Instant;

const MIB: u64 = 1024 * 1024;
const RESERVE: u64 = 512 * MIB;
const WARN_SPACE: u64 = 2048 * MIB;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const WARN_IDLE: Duration = Duration::from_secs(60);

#[cfg(windows)]
fn free_space(directory: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut path: Vec<_> = directory.as_os_str().encode_wide().collect();
    // UNC share roots require the trailing separator.
    if !path.ends_with(&[b'\\' as u16]) && !path.ends_with(&[b'/' as u16]) {
        path.push(b'\\' as u16);
    }
    path.push(0);
    let mut available = 0;
    // SAFETY: path is NUL-terminated and both it and the u64 output live through the call.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

#[cfg(unix)]
fn free_space(directory: &Path) -> io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(directory.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: statvfs writes the output structure on success only.
    let stats = unsafe {
        if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stats.assume_init()
    };
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

pub fn require_space(directory: &Path, extra_bytes: u64) -> Result<(), String> {
    match free_space(directory) {
        Ok(available) => check_space(available, extra_bytes),
        Err(error) => {
            // Some network filesystems allow writes but do not report a quota.
            recording_log::event(
                "WARN",
                "disk_space_unavailable",
                None,
                None,
                json!({"error":error.to_string()}),
            );
            Ok(())
        }
    }
}

fn check_space(available: u64, extra_bytes: u64) -> Result<(), String> {
    let required = RESERVE.saturating_add(extra_bytes);
    if available < required {
        return Err(format!(
            "保存目录空间不足，剩余 {} MiB，至少需要 {} MiB（含 512 MiB 预留空间）",
            available / MIB,
            required.div_ceil(MIB)
        ));
    }
    Ok(())
}

// Give FFmpeg's own timeouts and configured reconnect attempts time to run.
pub fn stall_limit(settings: &AppSettings) -> Duration {
    let mut seconds = settings.ffmpeg_rw_timeout_secs;
    if settings.ffmpeg_reconnect_enabled {
        seconds = seconds
            .saturating_mul(1 + u64::from(settings.ffmpeg_reconnect_max_retries))
            .saturating_add(settings.ffmpeg_reconnect_delay_total_max_secs);
    }
    Duration::from_secs(seconds.saturating_add(10).max(120))
}

struct Output {
    path: std::path::PathBuf,
    segments: Option<SegmentOutput>,
    index: u32,
}

impl Output {
    fn sample(&mut self) -> (Option<u64>, Option<u64>) {
        if let Some(output) = &self.segments {
            while output.next_exists(self.index) {
                self.index += 1;
                self.path = output.path(self.index).into();
            }
        }
        let free = self.path.parent().and_then(|dir| free_space(dir).ok());
        (free, self.path.metadata().ok().map(|m| m.len()))
    }
}

struct Progress {
    media_us: u64,
    file: (u32, u64),
    last_change: Instant,
}

impl Progress {
    fn new(now: Instant) -> Self {
        Self {
            media_us: 0,
            file: (1, 0),
            last_change: now,
        }
    }

    fn observe(&mut self, now: Instant, media_us: u64, index: u32, size: Option<u64>) -> Duration {
        // Windows may cache the size of an open file. Either signal is sufficient.
        // A new segment also counts, even when it is smaller than its predecessor.
        let file = (index, size.unwrap_or_default());
        if media_us > self.media_us || file > self.file || size.is_none() {
            self.last_change = now;
        }
        self.media_us = media_us;
        self.file = self.file.max(file);
        now.duration_since(self.last_change)
    }
}

fn warning(free: Option<u64>, size: Option<u64>, idle: Duration) -> Option<String> {
    let mut messages = Vec::new();
    match free {
        Some(bytes) if bytes < WARN_SPACE => {
            messages.push("磁盘剩余空间不足 2 GiB，请及时释放空间")
        }
        None => messages.push("无法检测磁盘剩余空间，请检查保存目录"),
        _ => {}
    }
    if size.is_none() {
        messages.push("无法读取录制文件大小，请检查保存目录");
    } else if idle >= WARN_IDLE {
        messages.push("录制进度已停滞至少 60 秒，请检查直播和网络");
    }
    (!messages.is_empty()).then(|| messages.join("。"))
}

fn stop_reason(
    free: Option<u64>,
    idle: Duration,
    limit: Duration,
    recovery_enabled: bool,
) -> Option<ProtectionStop> {
    if free.is_some_and(|bytes| bytes < RESERVE) {
        Some(ProtectionStop::LowDisk)
    } else if recovery_enabled && idle >= limit {
        Some(ProtectionStop::Stalled)
    } else {
        None
    }
}

pub async fn watch(
    app: AppHandle,
    room_id: i64,
    task_id: i64,
    path: String,
    segments: Option<SegmentOutput>,
    limit: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut output = Output {
        path: path.into(),
        segments,
        index: 1,
    };
    let mut progress = Progress::new(Instant::now());
    let mut previous = None;
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(SAMPLE_INTERVAL) => {}
        }
        // Disk probes, in particular on a network share, must not block the
        // async workers or hold the DB lock while other rooms are being polled.
        let Ok((next, (free, size))) = tokio::task::spawn_blocking(move || {
            let sample = output.sample();
            (output, sample)
        })
        .await
        else {
            break;
        };
        output = next;
        let state = app.state::<AppState>();
        let Some(media) = state.recorder.monitoring_progress(task_id) else {
            break;
        };
        if state.lifecycle.is_exiting() {
            break;
        }
        let mut idle = progress.observe(Instant::now(), media.media_us(), output.index, size);
        if free.is_some_and(|bytes| bytes < RESERVE) || idle >= limit {
            let _start = state.start_lock.lock().await;
            // Another start or a settings change may have held the lock while
            // this stream resumed. Don't stop it on an outdated stall sample.
            let Some(latest) = state.recorder.monitoring_progress(task_id) else {
                break;
            };
            idle = progress.observe(Instant::now(), latest.media_us(), output.index, size);
            if let Some(reason) = stop_reason(
                free,
                idle,
                limit,
                state.settings().recording_recovery_enabled,
            ) {
                if !state.lifecycle.is_exiting()
                    && state.recorder.request_protective_stop(task_id, reason)
                {
                    recording_log::event(
                        "WARN",
                        "recording_protective_stop",
                        Some(task_id),
                        Some(room_id),
                        json!({"reason":reason, "available_bytes":free, "idle_secs":idle.as_secs(), "media_us":latest.media_us(), "size":size}),
                    );
                }
                break;
            }
        }
        let message = warning(free, size, idle);
        if message != previous {
            recording_log::event(
                if message.is_some() { "WARN" } else { "INFO" },
                "recording_health_changed",
                Some(task_id),
                Some(room_id),
                json!({"message":message, "available_bytes":free, "idle_secs":idle.as_secs(), "media_us":media.media_us(), "size":size}),
            );
            let _ = app.emit(
                "recording-health-changed",
                json!({"task_id":task_id, "room_id":room_id, "message":message}),
            );
            previous = message;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_checks_reserve_room_for_capture_and_remux() {
        assert!(check_space(RESERVE - 1, 0).is_err());
        assert!(check_space(RESERVE, 0).is_ok());
        assert!(check_space(RESERVE + MIB, MIB).is_ok());
        assert!(check_space(RESERVE + MIB - 1, MIB).is_err());
        assert!(warning(Some(WARN_SPACE), Some(0), Duration::ZERO).is_none());
        assert!(warning(Some(WARN_SPACE - 1), Some(0), Duration::ZERO)
            .unwrap()
            .contains("2 GiB"));
        assert!(warning(None, Some(0), Duration::ZERO).is_some());
        let both = warning(Some(WARN_SPACE - 1), Some(0), WARN_IDLE).unwrap();
        assert!(both.contains("磁盘") && both.contains("停滞"));
        assert_eq!(stop_reason(None, Duration::ZERO, WARN_IDLE, true), None);
        for enabled in [false, true] {
            assert_eq!(
                stop_reason(Some(RESERVE - 1), WARN_IDLE, WARN_IDLE, enabled),
                Some(ProtectionStop::LowDisk)
            );
            assert_eq!(
                stop_reason(Some(RESERVE), Duration::ZERO, WARN_IDLE, enabled),
                None
            );
        }
    }

    #[test]
    fn stall_requires_both_signals_to_stop_and_recovery_to_be_enabled() {
        let start = Instant::now();
        let mut progress = Progress::new(start);
        let mut observe = |seconds, us, index, size| {
            progress.observe(start + Duration::from_secs(seconds), us, index, size)
        };
        let free = Some(WARN_SPACE);
        let limit = stall_limit(&AppSettings::default());
        assert_eq!(limit, Duration::from_secs(120));
        assert!(warning(free, Some(0), observe(59, 0, 1, Some(0))).is_none());
        assert!(warning(free, Some(0), observe(60, 0, 1, Some(0))).is_some());
        let stalled = observe(120, 0, 1, Some(0));
        assert_eq!(stop_reason(free, stalled, limit, false), None);
        assert_eq!(
            stop_reason(free, stalled, limit, true),
            Some(ProtectionStop::Stalled)
        );
        assert_eq!(observe(121, 0, 1, Some(4000)), Duration::ZERO);
        assert_eq!(observe(180, 1, 1, Some(4000)), Duration::ZERO);
        assert_eq!(observe(239, 1, 2, Some(1)), Duration::ZERO);
        assert_eq!(observe(298, 1, 2, None), Duration::ZERO);
        assert_eq!(observe(303, 1, 2, Some(1)), SAMPLE_INTERVAL);
        assert_eq!(observe(423, 1, 2, Some(1)), Duration::from_secs(125));
    }

    #[test]
    fn stall_deadline_allows_for_ffmpeg_reconnect_and_long_timeouts() {
        let mut settings = AppSettings {
            ffmpeg_rw_timeout_secs: 150,
            ..Default::default()
        };
        assert_eq!(stall_limit(&settings).as_secs(), 160);
        settings.ffmpeg_reconnect_enabled = true;
        settings.ffmpeg_reconnect_max_retries = 2;
        settings.ffmpeg_reconnect_delay_total_max_secs = 50;
        assert_eq!(stall_limit(&settings).as_secs(), 510);
    }

    #[test]
    fn samples_the_current_segment_across_earlier_conversions() {
        let dir = tempfile::tempdir().unwrap();
        let segments = SegmentOutput::new(dir.path(), "主播", 60);
        let mut output = Output {
            path: segments.path(1).into(),
            segments: Some(segments.clone()),
            index: 1,
        };
        std::fs::write(&output.path, b"first").unwrap();
        let (available, size) = output.sample();
        assert!(available.is_some());
        assert_eq!(size, Some(5));
        std::fs::write(
            Path::new(&segments.path(2)).with_extension("mp4"),
            b"converted",
        )
        .unwrap();
        std::fs::write(segments.path(3), b"new").unwrap();
        assert_eq!(output.sample().1, Some(3));
        assert_eq!(output.index, 3);
    }
}
