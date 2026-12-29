use crate::recording_quality::VideoStream;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, watch};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const STDERR_TAIL_LINES: usize = 50;
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(10);
pub const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionStop {
    LowDisk,
    Stalled,
}

#[derive(Debug, Clone)]
pub struct RecordingExit {
    pub manually_stopped: bool,
    pub protection: Option<ProtectionStop>,
    pub status_success: bool,
    pub exit_code: Option<i32>,
    pub forced_stop_reason: Option<String>,
    pub wait_error: Option<String>,
    pub stderr_tail: Vec<String>,
}

impl RecordingExit {
    fn from_status(result: std::io::Result<ExitStatus>, manually_stopped: bool) -> Self {
        let (status_success, exit_code, wait_error) = match result {
            Ok(status) => (status.success(), status.code(), None),
            Err(error) => (false, None, Some(error.to_string())),
        };
        Self {
            manually_stopped,
            status_success,
            exit_code,
            protection: None,
            forced_stop_reason: None,
            wait_error,
            stderr_tail: Vec::new(),
        }
    }

    pub fn stopped_cleanly(&self) -> bool {
        self.status_success && self.forced_stop_reason.is_none() && self.wait_error.is_none()
    }
}

async fn stop_ffmpeg(
    child: &mut Child,
    mut stdin: Option<ChildStdin>,
    grace_period: Duration,
) -> RecordingExit {
    let graceful = tokio::time::timeout(grace_period, async {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Ok(status);
        }
        let input = stdin
            .as_mut()
            .ok_or_else(|| "FFmpeg 停止指令管道不可用".to_string())?;
        input
            .write_all(b"q\n")
            .await
            .map_err(|error| format!("发送 FFmpeg 停止指令失败: {error}"))?;
        input
            .flush()
            .await
            .map_err(|error| format!("发送 FFmpeg 停止指令失败: {error}"))?;
        // FFmpeg consumes q before EOF and writes buffered packets and the FLV trailer.
        drop(stdin.take());
        child.wait().await.map_err(|error| error.to_string())
    })
    .await;

    let forced_stop_reason = match graceful {
        Ok(Ok(status)) => return RecordingExit::from_status(Ok(status), true),
        Ok(Err(error)) => error,
        Err(_) => format!("FFmpeg 正常收尾超时（{} 秒）", grace_period.as_secs()),
    };
    // The process may have exited just as stdin closed or the deadline elapsed.
    if let Ok(Some(status)) = child.try_wait() {
        return RecordingExit::from_status(Ok(status), true);
    }
    let kill_error = child.start_kill().err().map(|error| error.to_string());
    let mut exit = RecordingExit::from_status(child.wait().await, true);
    exit.forced_stop_reason = Some(forced_stop_reason);
    if exit.wait_error.is_none() {
        exit.wait_error = kill_error;
    }
    exit
}

struct ActiveRecording {
    stop_tx: Option<oneshot::Sender<Option<ProtectionStop>>>,
    completion_rx: watch::Receiver<Option<Result<(), String>>>,
    stopped_for_exit: bool,
    stop_requested: bool,
    progress: Arc<Mutex<MediaProgress>>,
}

#[derive(Clone, Debug)]
pub struct MediaProgress {
    started: tokio::time::Instant,
    ended: Option<tokio::time::Instant>,
    first_us: Option<u64>,
    latest_us: u64,
}

impl Default for MediaProgress {
    fn default() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            ended: None,
            first_us: None,
            latest_us: 0,
        }
    }
}

impl MediaProgress {
    fn observe(&mut self, time_us: u64) {
        self.first_us.get_or_insert(time_us);
        self.latest_us = self.latest_us.max(time_us);
    }
    pub fn has_media(&self) -> bool {
        self.latest_us > 0
    }
    pub fn media_us(&self) -> u64 {
        self.latest_us
    }
    pub fn stable(&self) -> bool {
        self.ended
            .unwrap_or_else(tokio::time::Instant::now)
            .duration_since(self.started)
            >= Duration::from_secs(60)
            && self
                .first_us
                .is_some_and(|first| self.latest_us.saturating_sub(first) >= 60_000_000)
    }
    pub fn running(&self) -> bool {
        self.ended.is_none()
    }

    pub fn exited_at(&self) -> Option<tokio::time::Instant> {
        self.ended
    }
}

pub struct Completion {
    task_id: i64,
    receiver: watch::Receiver<Option<Result<(), String>>>,
}

impl Completion {
    pub async fn wait(mut self) -> Result<(), String> {
        loop {
            if let Some(result) = self.receiver.borrow().clone() {
                return result
                    .map_err(|error| format!("任务 {} 收尾失败: {}", self.task_id, error));
            }
            self.receiver
                .changed()
                .await
                .map_err(|_| format!("任务 {} 的录制进程状态通道已关闭", self.task_id))?;
        }
    }
}

pub struct Recorder {
    active_records: Arc<Mutex<HashMap<i64, ActiveRecording>>>,
    ffmpeg_path: String,
    logger: Option<Arc<crate::recording_log::RecordingLogger>>,
}

fn set_recording_proxy(cmd: &mut Command, proxy: Option<&reqwest::Url>) {
    // Only change this child's environment. Inherited NO_PROXY must not
    // bypass a proxy explicitly selected for recording.
    for key in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ] {
        cmd.env_remove(key);
    }
    if let Some(url) = proxy {
        // FFmpeg also reads http_proxy for HTTPS streams.
        cmd.env("http_proxy", url.as_str())
            .env("https_proxy", url.as_str());
    }
}

impl Recorder {
    pub fn new(ffmpeg_path: String) -> Self {
        Recorder {
            active_records: Arc::new(Mutex::new(HashMap::new())),
            ffmpeg_path,
            logger: crate::recording_log::logger(),
        }
    }

    #[cfg(test)]
    pub fn start_record<F, Fut>(
        &self,
        task_id: i64,
        stream_url: &str,
        output_path: &str,
        proxy: &str,
        on_exit: F,
    ) -> Result<(), String>
    where
        F: FnOnce(RecordingExit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let settings = crate::settings::AppSettings {
            proxy: proxy.to_string(),
            ..Default::default()
        };
        self.start_record_with_segments(task_id, stream_url, output_path, &settings, None, on_exit)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_record_with_segments<F, Fut>(
        &self,
        task_id: i64,
        stream_url: &str,
        output_path: &str,
        settings: &crate::settings::AppSettings,
        segments: Option<&crate::segments::SegmentOutput>,
        on_exit: F,
    ) -> Result<(), String>
    where
        F: FnOnce(RecordingExit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.start_record_before(
            task_id,
            stream_url,
            output_path,
            settings,
            segments,
            None,
            |_| {},
            on_exit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_record_before<F, Fut>(
        &self,
        task_id: i64,
        stream_url: &str,
        output_path: &str,
        settings: &crate::settings::AppSettings,
        segments: Option<&crate::segments::SegmentOutput>,
        deadline: Option<tokio::time::Instant>,
        on_video: impl FnOnce(Option<VideoStream>) + Send + 'static,
        on_exit: F,
    ) -> Result<(), String>
    where
        F: FnOnce(RecordingExit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        if stream_url.is_empty() {
            return Err("直播流地址为空，主播可能未开播".to_string());
        }
        settings.validate_ffmpeg()?;
        let proxy = settings.recording_proxy()?;

        if self.is_active(task_id) {
            return Err("该录制任务已经在运行".to_string());
        }

        if let Some(parent) = std::path::Path::new(output_path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {}", e))?;
        }

        let mut cmd = Command::new(&self.ffmpeg_path);
        cmd.args([
            "-y",
            "-stdin",
            "-hide_banner",
            "-loglevel",
            "level+info",
            "-nostats",
            "-progress",
            "pipe:1",
            "-stats_period",
            "1",
        ]);
        cmd.arg("-rw_timeout")
            .arg((settings.ffmpeg_rw_timeout_secs * 1_000_000).to_string());
        // HTTP options must precede -i; local files and other protocols do not
        // accept them. Each process uses the settings snapshot from its start.
        let is_http = reqwest::Url::parse(stream_url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
        if settings.ffmpeg_reconnect_enabled && is_http {
            cmd.args([
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_on_network_error",
                "1",
                "-reconnect_on_http_error",
                "500,502,503,504",
                "-reconnect_at_eof",
                "0",
                "-respect_retry_after",
                "1",
            ])
            .arg("-reconnect_max_retries")
            .arg(settings.ffmpeg_reconnect_max_retries.to_string())
            .arg("-reconnect_delay_max")
            .arg(settings.ffmpeg_reconnect_delay_max_secs.to_string())
            .arg("-reconnect_delay_total_max")
            .arg(settings.ffmpeg_reconnect_delay_total_max_secs.to_string());
        }
        cmd.args(["-i", stream_url, "-c", "copy"]);
        if let Some(segments) = segments {
            cmd.args(["-f", "segment", "-segment_format", "flv", "-segment_time"])
                .arg(segments.duration_secs.to_string())
                .args([
                    "-segment_start_number",
                    "1",
                    "-reset_timestamps",
                    "1",
                    "-segment_list_type",
                    "csv",
                    "-segment_list",
                ])
                .arg(&segments.manifest_path)
                .arg(&segments.output_pattern);
        } else {
            cmd.args(["-f", "flv", output_path]);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        cmd.as_std_mut().creation_flags(0x08000000); // CREATE_NO_WINDOW

        set_recording_proxy(&mut cmd, proxy.as_ref());

        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return Err("已到最长恢复时间，未启动新进程".into());
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "ffmpeg 未找到".to_string()
            } else {
                format!("启动 ffmpeg 录制失败: {}", e)
            }
        })?;
        // Child::wait closes child.stdin, even when used in select!. Keep it separately
        // so a later stop request can still ask FFmpeg to finalize its output.
        let stdin = child.stdin.take();
        let progress = Arc::new(Mutex::new(MediaProgress::default()));
        let progress_reader = progress.clone();
        let (frame_tx, frame_rx) = oneshot::channel();
        let progress_task = child.stdout.take().map(|stdout| {
            tokio::spawn(async move {
                let mut first_frame = Some(frame_tx);
                let mut has_video = false;
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if first_frame.is_some() {
                        if let Some(frames) = line.strip_prefix("frame=") {
                            has_video = true;
                            if frames.trim().parse::<u64>().is_ok_and(|n| n > 0) {
                                let _ = first_frame.take().unwrap().send(());
                            }
                        } else if !has_video && line.starts_with("progress=") {
                            // Audio-only output has no frame counter.
                            first_frame = None;
                        }
                    }
                    if let Some(time) = line
                        .strip_prefix("out_time_us=")
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        progress_reader.lock().unwrap().observe(time);
                    }
                }
            })
        });

        let (video_tx, video_rx) = oneshot::channel();
        let stderr_task = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(read_stderr_tail(stderr, video_tx)));

        // The two pipes may be read out of order. Only advertise a stream
        // after FFmpeg reports writing video. Never block either pipe on SQL.
        let video_task = tokio::spawn(async move {
            let video = if frame_rx.await.is_ok() {
                tokio::time::timeout(Duration::from_secs(2), video_rx)
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            on_video(video);
        });

        let (stop_tx, mut stop_rx) = oneshot::channel();
        let (completion_tx, completion_rx) = watch::channel(None);

        {
            let mut records = self.active_records.lock().map_err(|e| e.to_string())?;
            records.insert(
                task_id,
                ActiveRecording {
                    stop_tx: Some(stop_tx),
                    completion_rx,
                    stopped_for_exit: false,
                    stop_requested: false,
                    progress: progress.clone(),
                },
            );
        }

        let active_records = Arc::clone(&self.active_records);
        let logger = self.logger.clone();
        tokio::spawn(async move {
            let mut exit = tokio::select! {
                biased;
                reason = &mut stop_rx => {
                    let mut exit = stop_ffmpeg(&mut child, stdin, GRACEFUL_STOP_TIMEOUT).await;
                    exit.protection = reason.ok().flatten();
                    exit.manually_stopped = exit.protection.is_none();
                    exit
                },
                result = child.wait() => RecordingExit::from_status(result, false),
            };
            progress.lock().unwrap().ended = Some(tokio::time::Instant::now());
            if let Some(reader) = progress_task {
                let _ = reader.await;
            }

            if let Some(stderr_task) = stderr_task {
                exit.stderr_tail = stderr_task
                    .await
                    .unwrap_or_else(|error| vec![format!("读取 FFmpeg 错误输出失败: {error}")]);
            }

            // Short recordings can finish before the first periodic progress update.
            let _ = video_task.await;
            let result = finish_recording(logger.as_deref(), task_id, exit, on_exit).await;

            if let Ok(mut records) = active_records.lock() {
                records.remove(&task_id);
            }
            let _ = completion_tx.send(Some(result));
        });

        Ok(())
    }

    pub async fn stop_record(&self, task_id: i64) -> Result<bool, String> {
        let (stop_tx, mut completion_rx) = {
            let mut records = self.active_records.lock().map_err(|e| e.to_string())?;
            let Some(recording) = records.get_mut(&task_id) else {
                return Ok(false);
            };
            recording.stop_requested = true;
            (recording.stop_tx.take(), recording.completion_rx.clone())
        };

        if let Some(stop_tx) = stop_tx {
            let _ = stop_tx.send(None);
        }

        tokio::time::timeout(STOP_WAIT_TIMEOUT, async {
            loop {
                if let Some(result) = completion_rx.borrow().clone() {
                    return result;
                }
                completion_rx
                    .changed()
                    .await
                    .map_err(|_| "录制进程状态通道已关闭".to_string())?;
            }
        })
        .await
        .map_err(|_| "等待录制进程停止超时".to_string())??;

        Ok(true)
    }

    pub fn progress(&self, task_id: i64) -> Option<MediaProgress> {
        self.active_records
            .lock()
            .ok()?
            .get(&task_id)
            .map(|record| record.progress.lock().unwrap().clone())
    }

    pub fn monitoring_progress(&self, task_id: i64) -> Option<MediaProgress> {
        let records = self.active_records.lock().ok()?;
        let record = records.get(&task_id)?;
        record.stop_tx.as_ref()?;
        let progress = record.progress.lock().unwrap();
        progress.running().then(|| progress.clone())
    }

    // A protection stop still goes through normal FFmpeg finalization. Only an
    // explicit user stop should suppress a pending stall recovery.
    pub fn request_protective_stop(&self, task_id: i64, reason: ProtectionStop) -> bool {
        let mut records = self.active_records.lock().unwrap();
        let Some(record) = records.get_mut(&task_id) else {
            return false;
        };
        if record.stop_requested
            || record.stopped_for_exit
            || !record.progress.lock().unwrap().running()
        {
            return false;
        }
        record
            .stop_tx
            .take()
            .is_some_and(|sender| sender.send(Some(reason)).is_ok())
    }

    pub fn request_stop(&self, task_id: i64) {
        if let Some(record) = self.active_records.lock().unwrap().get_mut(&task_id) {
            record.stop_requested = true;
            if let Some(sender) = record.stop_tx.take() {
                let _ = sender.send(None);
            }
        }
    }

    pub fn stop_requested(&self, task_id: i64) -> bool {
        self.active_records
            .lock()
            .unwrap()
            .get(&task_id)
            .is_some_and(|record| record.stop_requested)
    }

    pub fn has_active_records(&self) -> Result<bool, String> {
        self.active_records
            .lock()
            .map(|records| !records.is_empty())
            .map_err(|e| e.to_string())
    }

    // Send every stop request before awaiting any completion. Background
    // conversions are tracked separately by the lifecycle guard.
    pub fn request_stop_all_for_exit(&self) -> Result<Vec<Completion>, String> {
        let mut records = self.active_records.lock().map_err(|e| e.to_string())?;
        let mut completions = Vec::with_capacity(records.len());
        for (&task_id, recording) in records.iter_mut() {
            recording.stopped_for_exit = true;
            completions.push(Completion {
                task_id,
                receiver: recording.completion_rx.clone(),
            });
            if let Some(sender) = recording.stop_tx.take() {
                let _ = sender.send(None);
            }
        }
        Ok(completions)
    }

    pub fn stopped_for_exit(&self, task_id: i64) -> bool {
        self.active_records
            .lock()
            .map(|records| {
                records
                    .get(&task_id)
                    .is_some_and(|record| record.stopped_for_exit)
            })
            .unwrap_or(false)
    }

    pub fn is_active(&self, task_id: i64) -> bool {
        self.active_records
            .lock()
            .map(|records| records.contains_key(&task_id))
            .unwrap_or(false)
    }
}

async fn read_stderr_tail(
    reader: impl AsyncRead + Unpin,
    video_tx: oneshot::Sender<VideoStream>,
) -> Vec<String> {
    let mut reader = BufReader::new(reader);
    let mut video_tx = Some(video_tx);
    let mut output = false;
    let mut tail = VecDeque::with_capacity(STDERR_TAIL_LINES);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let (line, failed) = match reader.read_until(b'\n', &mut bytes).await {
            Ok(0) => break,
            // FFmpeg on Windows may emit non-UTF-8 text. Keep collecting later lines.
            Ok(_) => (
                String::from_utf8_lossy(&bytes)
                    .trim_end_matches(['\r', '\n'])
                    .to_string(),
                false,
            ),
            Err(error) => (format!("读取 FFmpeg 错误输出失败: {error}"), true),
        };
        // With level+info the diagnostic tail must still contain only warnings
        // and errors. In particular, input URLs and metadata stay out of it.
        if let Some(info) = line.strip_prefix("[info] ") {
            if info.starts_with("Output #0,") {
                output = true;
            } else if output && video_tx.is_some() {
                if let Some(video) = VideoStream::parse(info) {
                    let _ = video_tx.take().unwrap().send(video);
                }
            }
            continue;
        }
        if line.contains("] [info] ") {
            continue;
        }
        if !failed
            && !["[warning]", "[error]", "[fatal]", "[panic]"]
                .iter()
                .any(|level| line.contains(level))
        {
            continue;
        }
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
        if failed {
            break;
        }
    }
    tail.into_iter().collect()
}

async fn finish_recording<F, Fut>(
    logger: Option<&crate::recording_log::RecordingLogger>,
    task_id: i64,
    exit: RecordingExit,
    on_exit: F,
) -> Result<(), String>
where
    F: FnOnce(RecordingExit) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    // Persist evidence before any DB access, live verification, segment work or remux.
    if let Some(logger) = logger {
        logger.process_exit(task_id, &exit);
    }
    let result = on_exit(exit).await;
    if let (Some(logger), Err(error)) = (logger, &result) {
        logger.write(
            "ERROR",
            "recording_finalize_failed",
            Some(task_id),
            None,
            serde_json::json!({"error": error}),
        );
    }
    result
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Ok(mut records) = self.active_records.lock() {
            for (_, mut recording) in records.drain() {
                if let Some(stop_tx) = recording.stop_tx.take() {
                    let _ = stop_tx.send(None);
                }
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{stop_ffmpeg, Recorder};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;
    use std::process::Stdio;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::process::Command;

    #[test]
    fn stable_progress_requires_wall_time_and_media_advancement_not_headers_or_start() {
        let mut progress = super::MediaProgress::default();
        progress.started -= Duration::from_secs(65);
        assert!(!progress.has_media());
        assert!(!progress.stable());
        progress.observe(90_000_000); // The first timestamp can start far from zero.
        assert!(progress.has_media());
        assert!(!progress.stable());
        progress.observe(149_999_999);
        assert!(!progress.stable());
        progress.observe(150_000_000);
        assert!(progress.stable());
        progress.started = tokio::time::Instant::now();
        assert!(!progress.stable()); // A fast downloaded file cannot reset the budget.
    }

    fn bundled_ffmpeg() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join("ffmpeg-x86_64-pc-windows-msvc.exe")
    }

    fn logged_records(dir: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("recorder.log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        String::from_utf8(request).unwrap()
    }

    #[tokio::test]
    async fn ffmpeg_obeys_recording_proxy_despite_inherited_proxy_and_bypass_rules() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = reqwest::Url::parse(&format!("http://{address}")).unwrap();
        for (custom, stream, expected_http) in [
            (
                false,
                format!("http://{address}/live.flv"),
                Some("GET /live.flv "),
            ),
            (false, format!("https://{address}/live.flv"), None),
            (
                true,
                "http://127.0.0.1:1/live.flv".into(),
                Some("GET http://127.0.0.1:1/live.flv "),
            ),
            (
                true,
                "https://127.0.0.1:1/live.flv".into(),
                Some("CONNECT 127.0.0.1:1 "),
            ),
        ] {
            let mut cmd = Command::new(bundled_ffmpeg());
            cmd.env("http_proxy", "http://127.0.0.1:1")
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .env("ALL_PROXY", "http://127.0.0.1:1")
                .env("NO_PROXY", if custom { "*" } else { "" })
                .args(["-nostdin", "-i", &stream, "-f", "null", "-"])
                .stderr(Stdio::null())
                .kill_on_drop(true);
            cmd.as_std_mut().creation_flags(0x08000000);
            super::set_recording_proxy(&mut cmd, custom.then_some(&proxy));
            let mut child = cmd.spawn().unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                if let Some(expected) = expected_http {
                    let request = read_http_request(&mut socket).await;
                    assert!(request.starts_with(expected), "{request}");
                } else {
                    // Direct HTTPS starts with a TLS handshake, not a CONNECT request.
                    assert_eq!(socket.read_u8().await.unwrap(), 0x16);
                }
                child.kill().await.unwrap();
            })
            .await
            .expect("FFmpeg must reach the chosen local endpoint");
        }
    }

    #[tokio::test]
    async fn http_reconnect_handles_transient_status_and_resumable_stream() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("fixture.flv");
        let output = dir.path().join("recovered.flv");
        let mut generator = Command::new(bundled_ffmpeg());
        generator
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=10",
                "-t",
                "4",
                "-c:v",
                "flv",
                "-f",
                "flv",
            ])
            .arg(&input)
            .kill_on_drop(true);
        generator.as_std_mut().creation_flags(0x08000000);
        assert!(generator.output().await.unwrap().status.success());
        let media = std::fs::read(input).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.flv", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let split = media.len() / 2;
            for attempt in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                if attempt == 0 {
                    socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                } else {
                    // Resumable HTTP source: intentionally break within a video
                    // packet, then serve exactly the requested remaining bytes.
                    // A server that resets the whole media stream is a different
                    // case and cannot be repaired by HTTP retry options alone.
                    let (header, bytes) = if attempt == 1 {
                        (format!("HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", media.len()), &media[..split])
                    } else {
                        assert!(
                            request.contains(&format!("Range: bytes={split}-")),
                            "{request}"
                        );
                        (format!("HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-flv\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", split, media.len() - 1, media.len(), media.len() - split), &media[split..])
                    };
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(bytes).await.unwrap();
                }
            }
        });
        let recorder = Recorder::new(bundled_ffmpeg().to_string_lossy().into_owned());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        recorder
            .start_record_with_segments(
                80,
                &url,
                output.to_str().unwrap(),
                &crate::settings::AppSettings {
                    ffmpeg_reconnect_enabled: true,
                    ..Default::default()
                },
                None,
                move |exit| async move {
                    let _ = sender.send(exit);
                    Ok(())
                },
            )
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(15), receiver).await;
        if result.is_err() {
            let _ = recorder.stop_record(80).await;
            server.abort();
        }
        let exit = result.expect("reconnection must finish").unwrap();
        assert!(exit.status_success, "{exit:?}");
        // Three completed server requests prove both retries occurred; the
        // bounded stderr tail may have dropped early reconnect messages.
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        let mut decoder = Command::new(bundled_ffmpeg());
        decoder
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&output)
            .args(["-f", "null", "-"])
            .kill_on_drop(true);
        decoder.as_std_mut().creation_flags(0x08000000);
        let decoded = decoder.output().await.unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        assert!(std::fs::metadata(output).unwrap().len() > 1024);
    }

    #[tokio::test]
    async fn http_retry_count_opt_out_and_non_retryable_statuses() {
        for (enabled, status, expected) in [
            (true, 503, 3),
            (false, 503, 1),
            (true, 403, 1),
            (true, 429, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/live.flv", listener.local_addr().unwrap());
            let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = count.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_http_request(&mut socket).await;
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            let settings = crate::settings::AppSettings {
                ffmpeg_reconnect_enabled: enabled,
                ffmpeg_reconnect_max_retries: 2,
                ffmpeg_rw_timeout_secs: 1,
                ..Default::default()
            };
            let recorder = Recorder::new(bundled_ffmpeg().to_string_lossy().into_owned());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            recorder
                .start_record_with_segments(
                    81,
                    &url,
                    dir.path().join("failed.flv").to_str().unwrap(),
                    &settings,
                    None,
                    move |exit| async move {
                        let _ = sender.send(exit);
                        Ok(())
                    },
                )
                .unwrap();
            let result = tokio::time::timeout(Duration::from_secs(10), receiver).await;
            server.abort();
            if result.is_err() {
                let _ = recorder.stop_record(81).await;
            }
            let exit = result.expect("retry limit must end failed input").unwrap();
            assert!(!exit.manually_stopped);
            assert!(!exit.status_success);
            assert_eq!(
                count.load(std::sync::atomic::Ordering::SeqCst),
                expected,
                "enabled={enabled}, status={status}, {exit:?}"
            );
        }
    }

    #[tokio::test]
    async fn manual_stop_ends_a_reconnecting_process() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.flv", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = count.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_http_request(&mut socket).await;
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let recorder = Recorder::new(bundled_ffmpeg().to_string_lossy().into_owned());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        recorder
            .start_record_with_segments(
                82,
                &url,
                dir.path().join("stopped.flv").to_str().unwrap(),
                &crate::settings::AppSettings {
                    ffmpeg_reconnect_enabled: true,
                    ..Default::default()
                },
                None,
                move |exit| async move {
                    let _ = sender.send(exit);
                    Ok(())
                },
            )
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            while count.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let stopped = tokio::time::timeout(Duration::from_secs(13), recorder.stop_record(82)).await;
        server.abort();
        ready.expect("FFmpeg must reach a retry before stopping");
        assert!(stopped.expect("stop must remain bounded").unwrap());
        let exit = receiver.await.unwrap();
        assert!(exit.manually_stopped, "{exit:?}");
        assert!(!recorder.is_active(82));
    }

    #[tokio::test]
    async fn detect_only_the_output_video_and_keep_info_out_of_diagnostics() {
        let input = concat!(
            "[info] Input #0, flv, from 'https://example.invalid/private':\n",
            "[info]   Stream #0:0: Video: h264, yuv420p, 960x720, 30 fps\n",
            "[segment @ 0x123] [info] Opening 'private[warning].flv' for writing\n",
            "[info] Output #0, segment, to 'out_%d.flv':\n",
            "[info]   Stream #0:0: Audio: aac, 48000 Hz, stereo\n",
            "[info]   Stream #0:1: Video: hevc (Main), yuv420p(tv, bt709), 1080x1920 [SAR 1:1 DAR 9:16], q=2-31, 29.97 fps, 30 tbr\r\n",
            "[http @ 0x123] [warning] retry\n",
            "[error] failed\n",
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tail = super::read_stderr_tail(input.as_bytes(), tx).await;
        assert_eq!(tail, ["[http @ 0x123] [warning] retry", "[error] failed"]);
        let video = rx.await.unwrap();
        assert_eq!(video.codec, "H.265");
        assert_eq!(
            (video.resolution.width, video.resolution.height),
            (1080, 1920)
        );
        assert_eq!(video.fps, Some(29.97));
    }

    #[tokio::test]
    async fn last_fifty_lines_are_saved_before_a_failing_finalizer() {
        let dir = tempfile::tempdir().unwrap();
        let logger = crate::recording_log::RecordingLogger::new(dir.path().into());
        let mut input = b"invalid utf8 \xff\n".to_vec();
        for index in 0..60 {
            input.extend_from_slice(format!("[error] 错误 {index}\r\n").as_bytes());
        }
        let tail =
            super::read_stderr_tail(input.as_slice(), tokio::sync::oneshot::channel().0).await;
        assert_eq!(tail.len(), 50);
        assert_eq!(tail.first().unwrap(), "[error] 错误 10");
        assert_eq!(tail.last().unwrap(), "[error] 错误 59");
        let exit = super::RecordingExit {
            manually_stopped: false,
            status_success: false,
            exit_code: Some(1),
            protection: None,
            forced_stop_reason: None,
            wait_error: None,
            stderr_tail: tail,
        };
        let result = super::finish_recording(Some(&logger), 77, exit, |_| async {
            let records = logged_records(dir.path());
            assert_eq!(
                records.len(),
                1,
                "process exit must be flushed before finalization"
            );
            assert_eq!(
                records[0]["details"]["stderr_tail"]
                    .as_array()
                    .unwrap()
                    .len(),
                50
            );
            assert_eq!(records[0]["details"]["reason"], "process_error");
            Err("数据库保存失败".into())
        })
        .await;
        assert_eq!(result.unwrap_err(), "数据库保存失败");
        let records = logged_records(dir.path());
        assert_eq!(records[1]["event"], "recording_finalize_failed");
        assert_eq!(records[1]["details"]["error"], "数据库保存失败");
    }

    #[tokio::test]
    async fn unavailable_logs_do_not_change_finalization_result() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "file").unwrap();
        let logger = crate::recording_log::RecordingLogger::new(blocked);
        let exit = super::RecordingExit {
            manually_stopped: true,
            status_success: true,
            exit_code: Some(0),
            protection: None,
            forced_stop_reason: None,
            wait_error: None,
            stderr_tail: vec![],
        };
        let called = std::sync::atomic::AtomicBool::new(false);
        super::finish_recording(Some(&logger), 78, exit, |exit| {
            assert!(exit.stopped_cleanly());
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
        assert!(called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(logger.info().last_error.is_some());
    }

    #[tokio::test]
    async fn real_ffmpeg_failure_is_logged_before_callback() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let mut recorder = Recorder::new(bundled_ffmpeg().to_string_lossy().into_owned());
        recorder.logger = Some(std::sync::Arc::new(
            crate::recording_log::RecordingLogger::new(logs.clone()),
        ));
        let (tx, rx) = tokio::sync::oneshot::channel();
        recorder
            .start_record(
                79,
                dir.path().join("missing.flv").to_str().unwrap(),
                dir.path().join("output.flv").to_str().unwrap(),
                "",
                move |exit| async move {
                    assert!(!exit.status_success);
                    let records = logged_records(&logs);
                    assert_eq!(records[0]["event"], "recording_process_exit");
                    assert!(!records[0]["details"]["stderr_tail"]
                        .as_array()
                        .unwrap()
                        .is_empty());
                    let _ = tx.send(());
                    Ok(())
                },
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn exit_requests_stop_every_record_and_waits_for_finalization_errors() {
        let recorder = Recorder::new("unused-ffmpeg".into());
        let mut stops = Vec::new();
        let mut completions = Vec::new();
        for task_id in 1..=3 {
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
            let (complete_tx, complete_rx) = tokio::sync::watch::channel(None);
            recorder.active_records.lock().unwrap().insert(
                task_id,
                super::ActiveRecording {
                    stop_tx: Some(stop_tx),
                    completion_rx: complete_rx,
                    stopped_for_exit: false,
                    stop_requested: false,
                    progress: std::sync::Arc::new(std::sync::Mutex::new(
                        super::MediaProgress::default(),
                    )),
                },
            );
            stops.push(stop_rx);
            completions.push(complete_tx);
        }
        let pending = recorder.request_stop_all_for_exit().unwrap();
        let duplicate = recorder.request_stop_all_for_exit().unwrap();
        for mut stop in stops {
            assert!(stop.try_recv().is_ok());
        }
        for task_id in 1..=3 {
            assert!(recorder.stopped_for_exit(task_id));
        }
        let waiting = tokio::spawn(async move {
            let mut errors = Vec::new();
            for completion in pending {
                if let Err(error) = completion.wait().await {
                    errors.push(error);
                }
            }
            errors
        });
        tokio::task::yield_now().await;
        assert!(
            !waiting.is_finished(),
            "process exit alone must not bypass file conversion/DB finalization"
        );
        for (index, complete) in completions.iter().enumerate() {
            complete
                .send(Some(if index == 1 {
                    Err("数据库保存失败".into())
                } else {
                    Ok(())
                }))
                .unwrap();
        }
        assert_eq!(
            waiting.await.unwrap(),
            vec!["任务 2 收尾失败: 数据库保存失败"]
        );
        let mut failures = 0;
        for completion in duplicate {
            if completion.wait().await.is_err() {
                failures += 1;
            }
        }
        assert_eq!(failures, 1);
    }

    fn assert_complete_flv(path: &Path) -> f64 {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[..3], b"FLV");
        let data_offset = u32::from_be_bytes(bytes[5..9].try_into().unwrap()) as usize;
        assert_eq!(&bytes[data_offset..data_offset + 4], &[0, 0, 0, 0]);
        let mut offset = data_offset + 4;
        let mut tags = 0;
        while offset < bytes.len() {
            assert!(offset + 11 <= bytes.len(), "incomplete FLV tag header");
            let size = ((bytes[offset + 1] as usize) << 16)
                | ((bytes[offset + 2] as usize) << 8)
                | bytes[offset + 3] as usize;
            let end = offset + 11 + size;
            assert!(
                end + 4 <= bytes.len(),
                "incomplete FLV packet at end of recording"
            );
            let previous_size = u32::from_be_bytes(bytes[end..end + 4].try_into().unwrap());
            assert_eq!(previous_size as usize, 11 + size);
            offset = end + 4;
            tags += 1;
        }
        assert!(tags > 2, "recording must contain media packets");
        let duration_key = b"\x00\x08duration\x00";
        let value_start = bytes
            .windows(duration_key.len())
            .position(|window| window == duration_key)
            .expect("FLV duration metadata")
            + duration_key.len();
        let duration = f64::from_be_bytes(bytes[value_start..value_start + 8].try_into().unwrap());
        assert!(duration > 0.0, "graceful stop must update FLV duration");
        duration
    }

    #[tokio::test]
    async fn manual_stop_flushes_live_h264_aac_and_handles_duplicate_requests() {
        let ffmpeg = bundled_ffmpeg();
        assert!(
            ffmpeg.exists(),
            "bundled FFmpeg required for recording regression tests"
        );
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("live-input.flv");
        let output = dir.path().join("stopped.flv");
        let mut generator = Command::new(&ffmpeg);
        generator
            .args([
                "-y",
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-f",
                "flv",
            ])
            .arg(&input)
            .kill_on_drop(true);
        generator.as_std_mut().creation_flags(0x08000000);
        let generated = tokio::time::timeout(Duration::from_secs(20), generator.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );

        // A paced local HTTP source exercises the same startup/stop path as a live room.
        let media = std::fs::read(&input).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.flv", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let byte = socket.read_u8().await.unwrap();
                request.push(byte);
            }
            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", media.len());
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            for chunk in media.chunks(16 * 1024) {
                if socket.write_all(chunk).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        let mut recorder = Recorder::new(ffmpeg.to_string_lossy().to_string());
        let logs = dir.path().join("logs");
        recorder.logger = Some(std::sync::Arc::new(
            crate::recording_log::RecordingLogger::new(logs.clone()),
        ));
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        recorder
            .start_record(
                74,
                &url,
                output.to_str().unwrap(),
                "",
                move |exit| async move {
                    let _ = exit_tx.send(exit);
                    Ok(())
                },
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(12), async {
            while std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0) < 64 * 1024 {
                assert!(
                    recorder.is_active(74),
                    "recording exited before stop request"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("wait for live recording data");
        let (first, second) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(recorder.stop_record(74), recorder.stop_record(74))
        })
        .await
        .expect("manual stop must finish promptly");
        assert!(first.unwrap());
        assert!(second.unwrap());
        let exit = exit_rx.await.unwrap();
        assert!(exit.manually_stopped);
        assert!(exit.stopped_cleanly(), "{exit:?}");
        assert_eq!(exit.exit_code, Some(0));
        assert!(!recorder.is_active(74));
        let records = logged_records(&logs);
        assert_eq!(records[0]["details"]["reason"], "manual_stop");
        assert_eq!(records[0]["details"]["exit_code"], 0);
        server.abort();
        let _ = server.await;

        let duration = assert_complete_flv(&output);
        assert!(
            duration < 30.0,
            "stop must occur before the source reaches EOF"
        );
        let mut decoder = Command::new(&ffmpeg);
        decoder
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-err_detect",
                "explode",
                "-i",
            ])
            .arg(&output)
            .args(["-f", "null", "-"])
            .kill_on_drop(true);
        decoder.as_std_mut().creation_flags(0x08000000);
        let decoded = tokio::time::timeout(Duration::from_secs(15), decoder.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        assert!(
            decoded.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
    }

    #[tokio::test]
    async fn forces_unresponsive_ffmpeg_to_exit_after_grace_period() {
        let mut command = Command::new(bundled_ffmpeg());
        command
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=s=32x32:r=1",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command.as_std_mut().creation_flags(0x08000000);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let started_at = std::time::Instant::now();
        let exit = tokio::time::timeout(
            Duration::from_secs(5),
            stop_ffmpeg(&mut child, stdin, Duration::from_millis(200)),
        )
        .await
        .expect("force stop must not hang");
        assert!(started_at.elapsed() >= Duration::from_millis(200));
        assert!(exit.manually_stopped);
        assert!(!exit.stopped_cleanly());
        assert!(exit.forced_stop_reason.as_deref().unwrap().contains("超时"));
        assert!(
            child.try_wait().unwrap().is_some(),
            "forced process must be reaped"
        );
    }

    #[tokio::test]
    async fn stopping_an_already_exited_process_does_not_report_forced_termination() {
        let mut command = Command::new(bundled_ffmpeg());
        command
            .arg("-version")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command.as_std_mut().creation_flags(0x08000000);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        assert!(child.wait().await.unwrap().success());
        let exit = stop_ffmpeg(&mut child, stdin, Duration::from_millis(200)).await;
        assert!(exit.stopped_cleanly(), "{exit:?}");
        assert!(exit.forced_stop_reason.is_none());
    }

    #[test]
    fn migration_is_blocked_while_a_recording_handle_is_still_active() {
        use crate::{migration, AppState, AutoRecorder, Database, DouyinParser};
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new("unused-ffmpeg".to_string());
        let (_, completion_rx) = tokio::sync::watch::channel(None);
        // Models the brief interval after DB finalization but before handle cleanup.
        recorder.active_records.lock().unwrap().insert(
            1,
            super::ActiveRecording {
                stop_tx: None,
                completion_rx,
                stopped_for_exit: false,
                stop_requested: false,
                progress: std::sync::Arc::new(std::sync::Mutex::new(
                    super::MediaProgress::default(),
                )),
            },
        );
        let state = AppState {
            db: Mutex::new(Database::new(&dir.path().join("source.db")).unwrap()),
            recorder,
            parser: DouyinParser::new(),
            auto_recorder: AutoRecorder::new(),
            recoveries: crate::recovery::Recoveries::default(),
            settings: Default::default(),
            start_lock: tokio::sync::Mutex::new(()),
            lifecycle: Default::default(),
        };
        let target = dir.path().join("target.db");
        let config = dir.path().join("settings.json");
        assert!(
            migration::migrate_database(&state, target.to_str().unwrap(), &config)
                .unwrap_err()
                .contains("录制或结束处理中")
        );
        assert!(!target.exists());
        assert!(!config.exists());
    }

    #[tokio::test]
    async fn observes_natural_ffmpeg_exit_and_removes_active_record() {
        let ffmpeg = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join("ffmpeg-x86_64-pc-windows-msvc.exe");
        if !ffmpeg.exists() {
            return;
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!(
            "douyin-recorder-lifecycle-{}-{}",
            std::process::id(),
            nonce
        ));
        std::fs::create_dir_all(&temp_dir).expect("create lifecycle test directory");
        let input_path = temp_dir.join("finite-input.flv");
        let output_path = temp_dir.join("finite-output.flv");

        let mut generator = StdCommand::new(&ffmpeg);
        generator
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=32x32:r=1",
                "-t",
                "1",
                "-c:v",
                "flv",
                "-f",
                "flv",
            ])
            .arg(&input_path)
            .creation_flags(0x08000000);
        assert!(generator
            .status()
            .expect("run ffmpeg fixture generator")
            .success());

        let recorder = Recorder::new(ffmpeg.to_string_lossy().to_string());
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        recorder
            .start_record(
                42,
                input_path.to_str().expect("input path is utf-8"),
                output_path.to_str().expect("output path is utf-8"),
                "",
                move |exit| async move {
                    let _ = exit_tx.send(exit);
                    Ok(())
                },
            )
            .expect("start finite recording");

        let exit = tokio::time::timeout(Duration::from_secs(10), exit_rx)
            .await
            .expect("ffmpeg did not exit in time")
            .expect("recording exit callback dropped");
        assert!(!exit.manually_stopped);
        assert!(exit.status_success);
        assert!(
            std::fs::metadata(&output_path)
                .expect("output file exists")
                .len()
                > 0
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!recorder.is_active(42));

        let _ = std::fs::remove_file(input_path);
        let _ = std::fs::remove_file(output_path);
        let _ = std::fs::remove_dir(temp_dir);
    }

    #[tokio::test]
    async fn ends_stalled_http_input_after_read_timeout() {
        let ffmpeg = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join("ffmpeg-x86_64-pc-windows-msvc.exe");
        if !ffmpeg.exists() {
            return;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled server");
        let address = listener.local_addr().expect("read stalled server address");
        let server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                std::future::pending::<()>().await;
            }
        });

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let output_path = std::env::temp_dir().join(format!(
            "douyin-recorder-stalled-{}-{}.flv",
            std::process::id(),
            nonce
        ));
        let input_url = format!("http://{}/stalled.flv", address);
        let recorder = Recorder::new(ffmpeg.to_string_lossy().to_string());
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let started_at = std::time::Instant::now();
        let settings = crate::settings::AppSettings {
            ffmpeg_rw_timeout_secs: 1,
            ffmpeg_reconnect_enabled: false,
            ..Default::default()
        };
        recorder
            .start_record_with_segments(
                43,
                &input_url,
                output_path.to_str().expect("output path is utf-8"),
                &settings,
                None,
                move |exit| async move {
                    let _ = exit_tx.send(exit);
                    Ok(())
                },
            )
            .expect("start stalled recording");

        let result = tokio::time::timeout(Duration::from_secs(8), exit_rx).await;
        server.abort();
        if result.is_err() {
            let _ = recorder.stop_record(43).await;
        }
        let exit = result
            .expect("stalled ffmpeg did not honor read timeout")
            .expect("recording exit callback dropped");
        let elapsed = started_at.elapsed();
        assert!(!exit.manually_stopped);
        assert!(elapsed >= Duration::from_secs(1));
        assert!(elapsed < Duration::from_secs(8));

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!recorder.is_active(43));
        let _ = std::fs::remove_file(output_path);
    }
}
