use reqwest::header::{HeaderMap, HeaderValue, COOKIE, REFERER, USER_AGENT};
use serde::Deserialize;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

use crate::recording_log::RecordingLogger;
use crate::settings::{normalize_quality, AppSettings, VideoCodecPreference};

mod diagnostics;
mod origin;
use diagnostics::ApiTrace;
pub(crate) use diagnostics::QualityDiagnostics;
mod quality;
pub(crate) use quality::{CodecResolutions, Resolution};
use quality::{StreamQuality, StreamUrl};

const DOUYIN_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const SESSION_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const REFRESH_SESSION_BACKOFF: Duration = Duration::from_secs(2);
const REFRESH_LIMIT_BACKOFF: Duration = Duration::from_secs(5);
pub const AUTO_CHECK_CONCURRENCY: usize = 2;
const DOUYIN_SESSION_REJECTED_STATUS: u16 = 444;
const SESSION_URL: &str = "https://live.douyin.com";
const ROOM_API_URL: &str = "https://live.douyin.com/webcast/room/web/enter/";

#[derive(Clone, Copy)]
pub enum RequestSource {
    AddRoom,
    ManualRefresh,
    ManualStart,
    AutoCheck,
    RecordingVerification,
    RecordingRecovery,
}

impl RequestSource {
    fn label(self) -> &'static str {
        match self {
            Self::AddRoom => "添加房间",
            Self::ManualRefresh => "手动刷新",
            Self::ManualStart => "手动开始录制",
            Self::AutoCheck => "自动检测",
            Self::RecordingVerification => "录制结束复核",
            Self::RecordingRecovery => "断流恢复",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LiveInfo {
    pub platform: String,
    pub room_id: String,
    pub anchor_name: String,
    pub room_title: String,
    pub cover_url: String,
    pub avatar_url: String,
    pub is_live: bool,
    pub stream_url: String,
    pub requested_quality: String,
    pub video_codec: VideoCodecPreference,
    pub stream_quality: StreamQuality,
    pub quality_rechecks: usize,
    pub(crate) diagnostics: Option<QualityDiagnostics>,
    pub(crate) broadcast_id: Option<String>,
}

impl LiveInfo {
    pub fn missing_stream_message(&self) -> &'static str {
        if self.video_codec == VideoCodecPreference::H264Only {
            "未找到标明为 H.264 的可用视频流，请稍后重试或更改视频编码偏好"
        } else {
            "直播流地址为空，稍后重新检查"
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParseError {
    message: String,
    rate_limited: bool,
    authentication_failed: bool,
    session_unavailable: bool,
}

impl ParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rate_limited: false,
            authentication_failed: false,
            session_unavailable: false,
        }
    }

    fn http(status: reqwest::StatusCode) -> Self {
        let session_rejected = status.as_u16() == DOUYIN_SESSION_REJECTED_STATUS;
        Self {
            session_unavailable: false,
            message: if session_rejected {
                "抖音 API 拒绝了当前会话: HTTP 444".to_string()
            } else {
                format!("抖音 API 返回错误: HTTP {}", status)
            },
            rate_limited: status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::FORBIDDEN
                || session_rejected,
            authentication_failed: status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
                || session_rejected,
        }
    }

    pub fn is_rate_limited(&self) -> bool {
        self.rate_limited
    }

    pub fn is_authentication_failed(&self) -> bool {
        self.authentication_failed
    }

    pub fn refresh_backoff(&self) -> Duration {
        if self.rate_limited || self.authentication_failed {
            REFRESH_LIMIT_BACKOFF
        } else if self.session_unavailable {
            REFRESH_SESSION_BACKOFF
        } else {
            Duration::ZERO
        }
    }
}

impl Display for ParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

struct ClientSession {
    proxy: String,
    client: reqwest::Client,
    ttwid: String,
    created_at: Instant,
    created_local: chrono::DateTime<chrono::Local>,
}

pub struct DouyinParser {
    session: Mutex<Option<Arc<ClientSession>>>,
    // Only manual room refreshes share a failed initialization. A recording
    // request can still obtain a working session during the cooldown.
    refresh_failure: Mutex<Option<(String, tokio::time::Instant, ParseError)>>,
    // Serialize optional quality checks independently of regular room requests.
    quality_cooldown: Mutex<Option<tokio::time::Instant>>,
    auto_slots: Semaphore,
    manual_slots: Semaphore,
    verification_slots: Semaphore,
    logger: Option<Arc<RecordingLogger>>,
    #[cfg(test)]
    pub test_endpoints: Option<(String, String)>,
}

impl DouyinParser {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
            refresh_failure: Mutex::new(None),
            quality_cooldown: Mutex::new(None),
            auto_slots: Semaphore::new(AUTO_CHECK_CONCURRENCY),
            manual_slots: Semaphore::new(2),
            verification_slots: Semaphore::new(2),
            logger: crate::recording_log::logger(),
            #[cfg(test)]
            test_endpoints: None,
        }
    }

    pub async fn parse_douyin_url(
        &self,
        url: &str,
        settings: &AppSettings,
        source: RequestSource,
    ) -> Result<LiveInfo, ParseError> {
        #[cfg(test)]
        if let Some((session, room)) = &self.test_endpoints {
            return self
                .parse_with_endpoints(url, settings, source, session, room)
                .await;
        }
        self.parse_with_endpoints(url, settings, source, SESSION_URL, ROOM_API_URL)
            .await
    }

    pub async fn parse_for_recovery(
        &self,
        url: &str,
        settings: &AppSettings,
        source: RequestSource,
        ticket: &mut crate::recovery::Ticket,
    ) -> Result<LiveInfo, ParseError> {
        #[cfg(test)]
        if let Some((session, room)) = &self.test_endpoints {
            return self
                .parse_bounded(url, settings, source, session, room, Some(ticket))
                .await;
        }
        self.parse_bounded(
            url,
            settings,
            source,
            SESSION_URL,
            ROOM_API_URL,
            Some(ticket),
        )
        .await
    }

    // Endpoints are supplied internally so tests exercise real HTTP without contacting Douyin.
    async fn parse_with_endpoints(
        &self,
        url: &str,
        settings: &AppSettings,
        source: RequestSource,
        session_url: &str,
        room_api_url: &str,
    ) -> Result<LiveInfo, ParseError> {
        self.parse_bounded(url, settings, source, session_url, room_api_url, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn parse_bounded(
        &self,
        url: &str,
        settings: &AppSettings,
        source: RequestSource,
        session_url: &str,
        room_api_url: &str,
        mut ticket: Option<&mut crate::recovery::Ticket>,
    ) -> Result<LiveInfo, ParseError> {
        let room_id = extract_room_id(url)?;
        let recording = ticket.is_some()
            || matches!(
                source,
                RequestSource::ManualStart | RequestSource::AutoCheck
            );
        let origin_recording = recording && normalize_quality(&settings.quality) == "ORIGIN";
        // A bulk refresh cannot consume the slots needed to recover a live recording.
        let slots = match source {
            RequestSource::AutoCheck => &self.auto_slots,
            RequestSource::RecordingVerification | RequestSource::RecordingRecovery => {
                &self.verification_slots
            }
            _ => &self.manual_slots,
        };
        let started = Instant::now();
        let mut rejected = None;
        for attempt in 0..2 {
            let mut trace = ApiTrace::new(
                self.logger.as_deref(),
                ticket.is_some(),
                !settings.proxy.trim().is_empty(),
            );
            let mut requested_session = None;
            let mut result = bounded(ticket.as_deref_mut(), async {
                trace.stage = "session_queue";
                let _permit = slots.acquire().await.expect("parser slots stay open");
                let session = {
                    // Only session initialization is serialized. A late rejection
                    // of an old session must not invalidate another room's refresh.
                    let mut cached = self.session.lock().await;
                    trace.stage = "session";
                    if cached.as_ref().is_some_and(|current| {
                        rejected
                            .as_ref()
                            .is_some_and(|old| Arc::ptr_eq(old, current))
                    }) {
                        *cached = None;
                    }
                    if cached.as_ref().is_none_or(|current| {
                        current.proxy != settings.proxy.trim()
                            || current.created_at.elapsed() >= SESSION_TTL
                    }) {
                        trace.session_source = match cached.as_ref() {
                            Some(s) if s.proxy != settings.proxy.trim() => "代理变更",
                            Some(_) => "缓存过期",
                            None if rejected.is_some() => "鉴权刷新",
                            None => "新建会话",
                        };
                        let session = if matches!(source, RequestSource::ManualRefresh) {
                            self.build_refresh_session(settings, session_url, &mut trace)
                                .await?
                        } else {
                            build_session(settings, session_url, &mut trace).await?
                        };
                        *cached = Some(Arc::new(session));
                    }
                    cached.as_ref().expect("session initialized").clone()
                };
                requested_session = Some(session.clone());
                request_room(
                    &session,
                    &room_id,
                    &settings.quality,
                    settings.video_codec,
                    recording,
                    room_api_url,
                    &mut trace,
                )
                .await
            })
            .await;
            // Even when cancellation interrupts an error-body read, preserve the
            // already received HTTP classification for monitoring cooldowns.
            if let (Err(error), Some(status)) = (&mut result, trace.http_status) {
                if let Ok(status) = reqwest::StatusCode::from_u16(status) {
                    if !status.is_success() {
                        let http = ParseError::http(status);
                        error.rate_limited |= http.rate_limited;
                        error.authentication_failed |= http.authentication_failed;
                    }
                }
            }
            let round = trace.finish(
                self.logger.as_deref(),
                &room_id,
                source,
                attempt + 1,
                None,
                ticket.as_deref(),
                &result,
            );
            match result {
                Ok(mut info) if recording && info.is_live && !info.stream_url.is_empty() => {
                    let mut diagnostics = QualityDiagnostics::first(round);
                    if origin_recording && info.stream_quality.needs_recheck() {
                        self.recheck_origin(
                            &mut info,
                            &mut diagnostics,
                            &requested_session.expect("successful request has a session"),
                            source,
                            attempt + 1,
                            (session_url, room_api_url),
                            ticket,
                        )
                        .await?;
                    } else if origin_recording && info.stream_quality.reached_source() {
                        diagnostics.stop_reason = "首次获取已达到主播推流分辨率".into();
                    } else if !origin_recording {
                        diagnostics.stop_reason = "仅原画档位会复查".into();
                    } else if info.stream_quality.above_720() {
                        diagnostics.stop_reason = "首轮分辨率短边已超过 720 像素，未复查".into();
                    } else if info.stream_quality.source.is_some()
                        && info.stream_quality.resolution.is_some()
                    {
                        diagnostics.stop_reason = "主播推流标注短边未超过 720 像素，未复查".into();
                    } else {
                        diagnostics.stop_reason = "缺少可比较的分辨率，未复查".into();
                    }
                    diagnostics.elapsed_ms = started.elapsed().as_millis() as u64;
                    info.diagnostics = Some(diagnostics);
                    return Ok(info);
                }
                Err(error)
                    if requested_session.is_some()
                        && ticket.as_ref().is_none_or(|t| t.usable())
                        && should_refresh_session(&error, attempt) =>
                {
                    rejected = requested_session;
                }
                result => return result,
            }
        }

        Err(ParseError::new("抖音登录会话刷新后仍然无效"))
    }

    // Called under the existing session lock, only when no usable session exists.
    async fn build_refresh_session(
        &self,
        settings: &AppSettings,
        session_url: &str,
        trace: &mut ApiTrace,
    ) -> Result<ClientSession, ParseError> {
        let proxy = settings.proxy.trim();
        let mut failure = self.refresh_failure.lock().await;
        if let Some((key, until, error)) = failure.as_ref() {
            if key == proxy && tokio::time::Instant::now() < *until {
                trace.stage = "session_cooldown";
                trace.session_source = "等待会话重试";
                return Err(error.clone());
            }
        }
        *failure = None;
        build_session(settings, session_url, trace)
            .await
            .map_err(|mut error| {
                error.session_unavailable = true;
                let until = tokio::time::Instant::now() + error.refresh_backoff();
                *failure = Some((proxy.to_owned(), until, error.clone()));
                error
            })
    }
}

// Keep cancellation inside the parser so partially received HTTP diagnostics are
// flushed before the future returns; an outer timeout would silently drop them.
fn recovery_context(
    mut record: serde_json::Value,
    ticket: Option<&crate::recovery::Ticket>,
) -> serde_json::Value {
    if let Some(ticket) = ticket {
        record["recovery_id"] = ticket.id.into();
        record["task_id"] = ticket.task_id.into();
        record["room_id"] = ticket.room_id.into();
    }
    record
}

async fn bounded<T>(
    ticket: Option<&mut crate::recovery::Ticket>,
    future: impl std::future::Future<Output = Result<T, ParseError>>,
) -> Result<T, ParseError> {
    let Some(ticket) = ticket else {
        return future.await;
    };
    tokio::select! {
        biased;
        _ = ticket.interrupted() => Err(ParseError::new(if ticket.cancel.borrow().is_some() {
            "断流恢复已取消，请求未完成"
        } else { "断流恢复已到截止时间，请求未完成" })),
        result = future => result,
    }
}

fn should_refresh_session(error: &ParseError, attempt: usize) -> bool {
    error.authentication_failed && attempt == 0
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    data: ApiData,
}

#[derive(Debug, Deserialize)]
struct ApiData {
    data: Vec<RoomData>,
    // An absent or malformed alternate stream must not break a valid room.
    web_stream_url: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RoomData {
    id_str: Option<serde_json::Value>,
    id: Option<serde_json::Value>,
    status: Option<i64>,
    title: Option<String>,
    owner: Option<Owner>,
    cover: Option<Cover>,
    #[serde(rename = "stream_url")]
    stream_url: Option<StreamUrl>,
}

#[derive(Debug, Deserialize)]
struct Owner {
    nickname: Option<String>,
    avatar_thumb: Option<AvatarThumb>,
}

#[derive(Debug, Deserialize)]
struct AvatarThumb {
    url_list: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct Cover {
    url_list: Option<Vec<String>>,
}

pub(crate) fn extract_room_id(url: &str) -> Result<String, ParseError> {
    let url = url.trim();

    if url.contains("live.douyin.com") {
        let path = url
            .split("live.douyin.com")
            .nth(1)
            .ok_or_else(|| ParseError::new("无法解析直播间链接"))?;
        let room_id = path
            .trim_start_matches('/')
            .split(['?', '#', '/'])
            .next()
            .unwrap_or("")
            .trim();
        if !room_id.is_empty() {
            return Ok(room_id.to_string());
        }
    }

    if url.contains("v.douyin.com") {
        return Err(ParseError::new(
            "暂不支持短链接，请复制完整的直播间链接 (live.douyin.com/...)",
        ));
    }

    Err(ParseError::new(
        "无法解析直播间ID，请输入 live.douyin.com 格式的链接",
    ))
}

fn build_client(settings: &AppSettings) -> Result<reqwest::Client, ParseError> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15));

    if let Some(url) = settings.recording_proxy().map_err(ParseError::new)? {
        builder = builder.proxy(
            reqwest::Proxy::all(url).map_err(|_| ParseError::new("抖音 HTTP 代理配置无效"))?,
        );
    }

    builder
        .build()
        .map_err(|error| ParseError::new(format!("创建 HTTP 客户端失败: {}", error)))
}

async fn build_session(
    settings: &AppSettings,
    session_url: &str,
    trace: &mut ApiTrace,
) -> Result<ClientSession, ParseError> {
    let client = build_client(settings)?;
    let ttwid = get_ttwid(&client, session_url, trace).await?;
    Ok(ClientSession {
        proxy: settings.proxy.trim().to_owned(),
        client,
        ttwid,
        created_at: Instant::now(),
        created_local: chrono::Local::now(),
    })
}

async fn get_ttwid(
    client: &reqwest::Client,
    session_url: &str,
    trace: &mut ApiTrace,
) -> Result<String, ParseError> {
    let response = client
        .get(session_url)
        .header(USER_AGENT, DOUYIN_UA)
        .send()
        .await
        .map_err(|error| ParseError::new(format!("获取 ttwid 失败: {}", error)))?;

    trace.session_http_status = Some(response.status().as_u16());
    trace.note_cookie_names(response.headers());
    if !response.status().is_success() {
        return Err(ParseError::http(response.status()));
    }

    for cookie in response.headers().get_all("set-cookie") {
        let cookie = cookie.to_str().unwrap_or("");
        if cookie.starts_with("ttwid=") {
            let ttwid = cookie
                .split(';')
                .next()
                .unwrap_or("")
                .strip_prefix("ttwid=")
                .unwrap_or("");
            if !ttwid.is_empty() {
                return Ok(ttwid.to_string());
            }
        }
    }

    Err(ParseError::new(
        "无法获取直播间会话标识 ttwid，抖音可能更新了接口",
    ))
}

async fn request_room(
    session: &ClientSession,
    room_id: &str,
    quality: &str,
    video_codec: VideoCodecPreference,
    recording: bool,
    room_api_url: &str,
    trace: &mut ApiTrace,
) -> Result<LiveInfo, ParseError> {
    trace.stage = "request";
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(DOUYIN_UA));
    headers.insert(
        REFERER,
        HeaderValue::from_static("https://live.douyin.com/"),
    );
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&format!("ttwid={}", session.ttwid))
            .map_err(|_| ParseError::new("直播间会话标识 ttwid 格式无效"))?,
    );

    let mut api_url = format!(
        "{}?aid=6383&app_name=douyin_web\
        &live_id=1&device_platform=web&language=zh-CN&enter_from=web_live\
        &cookie_enabled=true&browser_language=zh-CN&browser_platform=Win32\
        &browser_name=Chrome&browser_version=120&web_rid={}",
        room_api_url, room_id
    );
    let double_stream = recording && video_codec != VideoCodecPreference::H264Only;
    if double_stream {
        api_url.push_str("&is_need_double_stream=true");
    }

    trace.request(session, &api_url, double_stream, quality, video_codec);
    let response = session
        .client
        .get(&api_url)
        .headers(headers)
        .send()
        .await
        .map_err(|error| ParseError::new(format!("请求抖音 API 失败: {}", error)))?;

    let status = response.status();
    trace.note_cookie_names(response.headers());
    trace.http_status = Some(status.as_u16());
    if !status.is_success() && !trace.read_errors {
        return Err(ParseError::http(status));
    }
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) => {
            let message = format!("读取响应失败: {}", error);
            trace.body_error = Some(message.clone());
            // Reading an error body is diagnostic only; preserve HTTP retry classification.
            return Err(if status.is_success() {
                ParseError::new(message)
            } else {
                ParseError::http(status)
            });
        }
    };
    let parsed = if status.is_success() {
        parse_room_response_with_conclusion(&body, room_id, quality, video_codec)
    } else {
        Err(ParseError::http(status))
    };
    trace.body = Some(body);
    if let Ok((_, conclusion)) = &parsed {
        trace.conclusion = conclusion;
    }
    parsed.map(|(info, _)| info)
}

#[cfg(test)]
fn parse_room_response(body: &str, room_id: &str, quality: &str) -> Result<LiveInfo, ParseError> {
    parse_room_response_with_conclusion(body, room_id, quality, VideoCodecPreference::Auto)
        .map(|(info, _)| info)
}

fn parse_room_response_with_conclusion(
    body: &str,
    room_id: &str,
    quality: &str,
    video_codec: VideoCodecPreference,
) -> Result<(LiveInfo, &'static str), ParseError> {
    let preview: String = body.chars().take(100).collect();
    let api_response: ApiResponse = match serde_json::from_str(body) {
        Ok(response) => response,
        Err(error) => {
            // Finished rooms can return a business message instead of data.data.
            // Only this explicit signal confirms offline; other errors stay errors.
            let finished = serde_json::from_str::<serde_json::Value>(body).is_ok_and(|response| {
                response
                    .pointer("/data/message")
                    .and_then(|value| value.as_str())
                    == Some("room has finished")
            });
            if finished {
                return Ok((
                    LiveInfo {
                        platform: "douyin".to_string(),
                        room_id: room_id.to_string(),
                        ..Default::default()
                    },
                    "room has finished 明确下播",
                ));
            }
            return Err(ParseError::new(format!(
                "解析 API 响应失败: {} (响应: {})",
                error, preview
            )));
        }
    };
    let room = api_response
        .data
        .data
        .into_iter()
        .next()
        .ok_or_else(|| ParseError::new("API 返回的房间数据为空，直播间可能不存在"))?;

    // Unknown states must follow the existing check/recovery error path. Treating
    // them as offline would finish the recording and stop recovery prematurely.
    let is_live = match room.status {
        Some(2) => true,
        Some(4) => false,
        Some(status) => {
            return Err(ParseError::new(format!(
                "无法确认直播状态：未知的房间状态 {status}"
            )))
        }
        None => return Err(ParseError::new("无法确认直播状态：接口未返回房间状态")),
    };
    let anchor_name = room
        .owner
        .as_ref()
        .and_then(|owner| owner.nickname.clone())
        .unwrap_or_default();
    let room_title = room.title.unwrap_or_default();
    let cover_url = room
        .cover
        .as_ref()
        .and_then(|cover| cover.url_list.as_ref())
        .and_then(|urls| urls.first().cloned())
        .unwrap_or_default();
    let avatar_url = room
        .owner
        .as_ref()
        .and_then(|owner| owner.avatar_thumb.as_ref())
        .and_then(|avatar| avatar.url_list.as_ref())
        .and_then(|urls| urls.first().cloned())
        .unwrap_or_default();
    let (stream_url, stream_quality) = quality::select_stream(
        room.stream_url.as_ref(),
        api_response.data.web_stream_url,
        quality,
        video_codec,
    );
    let broadcast_id = [room.id_str, room.id]
        .into_iter()
        .flatten()
        .find_map(|id| match id {
            serde_json::Value::String(value) if !value.is_empty() => Some(value),
            serde_json::Value::Number(value) => Some(value.to_string()),
            _ => None,
        });

    Ok((
        LiveInfo {
            platform: "douyin".to_string(),
            room_id: room_id.to_string(),
            anchor_name,
            room_title,
            cover_url,
            avatar_url,
            is_live,
            stream_url,
            requested_quality: normalize_quality(quality).to_owned(),
            video_codec,
            stream_quality,
            quality_rechecks: 0,
            diagnostics: None,
            broadcast_id,
        },
        if is_live {
            "房间状态显示直播中"
        } else {
            "房间状态显示下播"
        },
    ))
}

#[cfg(test)]
fn get_best_stream_url(stream_url: &StreamUrl, preferred: &str) -> String {
    stream_url.select(preferred, VideoCodecPreference::Auto).0
}

#[cfg(test)]
mod tests {
    mod origin;

    use super::{
        get_best_stream_url, parse_room_response, should_refresh_session, ParseError, StreamUrl,
        DOUYIN_SESSION_REJECTED_STATUS,
    };
    use serde_json::{json, Value};

    fn mock_response(status: u16, body: &str, session: bool) -> String {
        format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{}\r\n{body}",
            body.len(), if session { "Set-Cookie: ttwid=test-session; Path=/\r\n" } else { "" })
    }

    async fn mock_server(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let byte =
                        tokio::time::timeout(std::time::Duration::from_secs(5), socket.read_u8())
                            .await
                            .unwrap()
                            .unwrap();
                    request.push(byte);
                }
                requests.push(String::from_utf8(request).unwrap());
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
            requests
        });
        (base, server)
    }

    fn diagnostic_parser(
        enabled: bool,
    ) -> (
        tempfile::TempDir,
        super::DouyinParser,
        std::sync::Arc<crate::recording_log::RecordingLogger>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let logger = std::sync::Arc::new(crate::recording_log::RecordingLogger::new(
            dir.path().join("logs"),
        ));
        logger.apply_settings(&crate::settings::AppSettings {
            api_log_enabled: enabled,
            ..Default::default()
        });
        let parser = super::DouyinParser {
            logger: Some(logger.clone()),
            ..super::DouyinParser::new()
        };
        (dir, parser, logger)
    }

    fn api_records(dir: &tempfile::TempDir) -> Vec<Value> {
        std::fs::read_to_string(dir.path().join("logs/douyin-api.log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn manual_refreshes_share_a_failed_session_but_recording_can_still_start() {
        let (base, server) = mock_server(vec![
            mock_response(444, "", false),
            mock_response(200, "", true),
            mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
            mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
        ])
        .await;
        let mut parser = super::DouyinParser::new();
        parser.test_endpoints = Some((base.clone(), format!("{base}/room")));
        let parser = std::sync::Arc::new(parser);
        let mut jobs = tokio::task::JoinSet::new();
        for id in 100..121 {
            let parser = parser.clone();
            jobs.spawn(async move {
                parser
                    .parse_douyin_url(
                        &format!("https://live.douyin.com/{id}"),
                        &Default::default(),
                        super::RequestSource::ManualRefresh,
                    )
                    .await
                    .unwrap_err()
            });
        }
        while let Some(result) = jobs.join_next().await {
            let error = result.unwrap();
            assert!(error.is_rate_limited());
            assert_eq!(error.refresh_backoff(), super::REFRESH_LIMIT_BACKOFF);
        }
        for source in [
            super::RequestSource::ManualStart,
            super::RequestSource::ManualRefresh,
        ] {
            parser
                .parse_douyin_url("https://live.douyin.com/123", &Default::default(), source)
                .await
                .unwrap();
        }
        let requests = server.await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.starts_with("GET / HTTP/"))
                .count(),
            2
        );
        assert!(requests[2..].iter().all(|r| r.starts_with("GET /room?")));
    }

    #[tokio::test]
    async fn manual_refresh_can_initialize_again_after_the_backoff() {
        let (base, server) = mock_server(vec![
            mock_response(200, "", false),
            mock_response(200, "", true),
            mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
        ])
        .await;
        let mut parser = super::DouyinParser::new();
        parser.test_endpoints = Some((base.clone(), format!("{base}/room")));
        let settings = Default::default();
        let refresh = || {
            parser.parse_douyin_url(
                "https://live.douyin.com/123",
                &settings,
                super::RequestSource::ManualRefresh,
            )
        };
        assert_eq!(
            refresh().await.unwrap_err().refresh_backoff(),
            super::REFRESH_SESSION_BACKOFF
        );
        tokio::time::pause();
        tokio::time::advance(super::REFRESH_SESSION_BACKOFF).await;
        tokio::time::resume();
        assert!(!refresh().await.unwrap().is_live);
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn switching_recording_proxy_rebuilds_the_session_and_routes_both_requests() {
        use super::RequestSource;
        let replies = [
            mock_response(200, "{}", true),
            mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
        ];
        let (base, direct) = mock_server([replies.clone(), replies.clone()].concat()).await;
        let (proxy, routed) = mock_server(replies.to_vec()).await;
        let parser = super::DouyinParser::new();
        for (address, source) in [
            ("", RequestSource::ManualRefresh),
            (proxy.as_str(), RequestSource::AutoCheck),
            ("  ", RequestSource::RecordingRecovery),
        ] {
            let settings = super::AppSettings {
                proxy: address.into(),
                ..Default::default()
            };
            parser
                .parse_with_endpoints(
                    "https://live.douyin.com/123",
                    &settings,
                    source,
                    &base,
                    &format!("{base}/room"),
                )
                .await
                .unwrap();
        }
        let direct = direct.await.unwrap();
        assert_eq!(direct.len(), 4);
        for [session, room] in direct.as_chunks::<2>().0 {
            assert!(session.starts_with("GET / HTTP/"));
            assert!(room.starts_with("GET /room?"));
        }
        let requests = routed.await.unwrap();
        assert!(requests[0].starts_with(&format!("GET {base}/ HTTP/")));
        assert!(requests[1].starts_with(&format!("GET {base}/room?")));
    }

    #[tokio::test]
    async fn recovery_probes_use_fresh_addresses_and_preserve_all_terminal_decisions() {
        use super::RequestSource;
        use crate::recovery::{probe_decision, ProbeDecision, Recoveries};
        for (status, body, decision) in [
            (
                200,
                r#"{"data":{"data":[{"status":2,"stream_url":{"flv_pull_url":{"ORIGIN":"http://127.0.0.1/new.flv"}}}]}}"#,
                ProbeDecision::Start,
            ),
            (
                200,
                r#"{"data":{"data":[{"status":2}]}}"#,
                ProbeDecision::Retry,
            ),
            (
                200,
                r#"{"data":{"data":[{"status":4}]}}"#,
                ProbeDecision::Offline,
            ),
            (200, r#"{"data":{"data":[{}]}}"#, ProbeDecision::Retry),
            (
                200,
                r#"{"data":{"data":[{"status":99}]}}"#,
                ProbeDecision::Retry,
            ),
            (
                200,
                r#"{"data":{"message":"room has finished"}}"#,
                ProbeDecision::Offline,
            ),
            (
                200,
                r#"{"data":{"message":"unknown error"}}"#,
                ProbeDecision::Retry,
            ),
            (500, "temporary", ProbeDecision::Retry),
            (401, "unauthorized", ProbeDecision::Stop),
            (429, "limited", ProbeDecision::Stop),
        ] {
            let (dir, parser, _) = diagnostic_parser(true);
            let mut responses = vec![
                mock_response(200, "{}", true),
                mock_response(500, "first check failed", false),
                mock_response(status, body, false),
            ];
            if status == 401 {
                responses.extend([
                    mock_response(200, "{}", true),
                    mock_response(status, body, false),
                ]);
            }
            let (base, server) = mock_server(responses).await;
            let registry = Recoveries::default();
            let mut ticket = registry.begin(1, 10, "manual", 120).unwrap();
            let settings = Default::default();
            let first = parser
                .parse_bounded(
                    "https://live.douyin.com/123",
                    &settings,
                    RequestSource::RecordingVerification,
                    &base,
                    &format!("{base}/room"),
                    Some(&mut ticket),
                )
                .await;
            assert_eq!(probe_decision(&first), ProbeDecision::Retry);
            let result = parser
                .parse_bounded(
                    "https://live.douyin.com/123",
                    &settings,
                    RequestSource::RecordingRecovery,
                    &base,
                    &format!("{base}/room"),
                    Some(&mut ticket),
                )
                .await;
            assert_eq!(probe_decision(&result), decision);
            if decision == ProbeDecision::Start {
                assert_eq!(result.unwrap().stream_url, "http://127.0.0.1/new.flv");
            }
            let records = api_records(&dir);
            assert_eq!(records.len(), if status == 401 { 3 } else { 2 });
            assert_eq!(records[0]["source"], "录制结束复核");
            assert_eq!(records[1]["source"], "断流恢复");
            if status == 401 {
                assert_eq!(records[2]["attempt"], 2);
            }
            assert_eq!(
                server.await.unwrap().len(),
                if status == 401 { 5 } else { 3 }
            );
        }
    }

    #[tokio::test]
    async fn cancelled_and_expired_partial_responses_are_logged_and_never_retried() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for cancel in [false, true] {
            let (dir, parser, _) = diagnostic_parser(true);
            let (session, session_server) = mock_server(vec![mock_response(200, "{}", true)]).await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let room_api = format!("http://{}/room", listener.local_addr().unwrap());
            let (sent, received) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n{",
                    )
                    .await
                    .unwrap();
                sent.send(()).unwrap();
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
            let registry = std::sync::Arc::new(crate::recovery::Recoveries::default());
            let mut ticket = registry.begin(1, 10, "manual", 120).unwrap();
            ticket.deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let id = ticket.id;
            let request = tokio::spawn(async move {
                parser
                    .parse_bounded(
                        "https://live.douyin.com/123",
                        &Default::default(),
                        super::RequestSource::RecordingRecovery,
                        &session,
                        &room_api,
                        Some(&mut ticket),
                    )
                    .await
            });
            received.await.unwrap();
            if cancel {
                tokio::time::sleep(Duration::from_millis(40)).await;
                registry.cancel(1, Some(id), crate::recovery::CancelReason::User, false);
            }
            let error = request.await.unwrap().unwrap_err();
            assert!(error
                .to_string()
                .contains(if cancel { "已取消" } else { "截止时间" }));
            let records = api_records(&dir);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["http_status"], 200);
            assert_eq!(records[0]["result"], "failed");
            assert!(records[0]["error"].as_str().unwrap().contains("请求未完成"));
            session_server.await.unwrap();
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_deadline_bounds_session_queue_and_does_not_poll_late_work() {
        use std::time::Duration;
        let (dir, parser, _) = diagnostic_parser(true);
        let _session = parser.session.lock().await;
        let registry = crate::recovery::Recoveries::default();
        let mut ticket = registry.begin(1, 10, "manual", 120).unwrap();
        let start = tokio::time::Instant::now();
        let error = parser
            .parse_bounded(
                "https://live.douyin.com/123",
                &Default::default(),
                super::RequestSource::RecordingRecovery,
                "unused",
                "unused",
                Some(&mut ticket),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("截止时间"));
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_secs(120)
        );
        assert_eq!(api_records(&dir)[0]["stage"], "session_queue");
        let called = std::sync::atomic::AtomicBool::new(false);
        assert!(super::bounded(Some(&mut ticket), async {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await
        .is_err());
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn blocked_polls_do_not_delay_recovery_or_discard_an_already_refreshed_session() {
        use super::RequestSource;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let offline = r#"{"data":{"data":[{"status":4}]}}"#;
        // The two delayed polls share the original session. Only the first 444
        // should fetch a replacement. The second poll can immediately reuse it.
        let (base, server) = mock_server(vec![
            mock_response(200, "{}", true),
            mock_response(200, offline, false),
            mock_response(200, "{}", true),
        ])
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow = format!("http://{}", listener.local_addr().unwrap());
        let parser = std::sync::Arc::new(super::DouyinParser::new());
        let mut blocked = vec![];
        let timeout = std::time::Duration::from_secs(4);
        for id in 1..=super::AUTO_CHECK_CONCURRENCY {
            let (parser, slow, base) = (parser.clone(), slow.clone(), base.clone());
            let poll = tokio::spawn(async move {
                parser
                    .parse_with_endpoints(
                        &format!("https://live.douyin.com/{id}"),
                        &Default::default(),
                        RequestSource::AutoCheck,
                        &base,
                        &slow,
                    )
                    .await
            });
            let (mut socket, _) = tokio::time::timeout(timeout, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = vec![];
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            blocked.push((socket, poll));
        }
        assert_eq!(parser.auto_slots.available_permits(), 0);
        let registry = crate::recovery::Recoveries::default();
        let mut ticket = registry.begin(3, 10, "manual", 5).unwrap();
        let recovered = parser
            .parse_bounded(
                "https://live.douyin.com/3",
                &Default::default(),
                RequestSource::RecordingRecovery,
                &base,
                &base,
                Some(&mut ticket),
            )
            .await
            .unwrap();
        assert!(!recovered.is_live);
        for (mut socket, poll) in blocked {
            socket
                .write_all(mock_response(444, "", false).as_bytes())
                .await
                .unwrap();
            let (mut retry, _) = tokio::time::timeout(timeout, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = vec![];
            while !request.ends_with(b"\r\n\r\n") {
                request.push(retry.read_u8().await.unwrap());
            }
            retry
                .write_all(mock_response(200, offline, false).as_bytes())
                .await
                .unwrap();
            assert!(!poll.await.unwrap().unwrap().is_live);
        }
        let calls = server.await.unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].starts_with("GET / HTTP") && calls[2].starts_with("GET / HTTP"));
    }

    #[tokio::test]
    async fn logs_actual_http_responses_and_conclusions_without_changing_results() {
        use super::RequestSource::*;
        let cases = [
            (
                200,
                r#"{"data":{"data":[{"status":2}]}}"#,
                "live",
                "房间状态显示直播中",
                AddRoom,
            ),
            (
                200,
                r#"{"data":{"data":[{"status":4}]}}"#,
                "offline",
                "房间状态显示下播",
                ManualRefresh,
            ),
            (
                200,
                r#"{"data":{"message":"room has finished","prompts":"直播已结束"}}"#,
                "offline",
                "room has finished 明确下播",
                RecordingVerification,
            ),
            (
                200,
                r#"{"data":{"message":"room not found"}}"#,
                "failed",
                "检测失败",
                ManualStart,
            ),
            (
                200,
                "<html>temporary error</html>",
                "failed",
                "检测失败",
                AutoCheck,
            ),
            (
                429,
                r#"{"data":{"message":"too many requests"}}"#,
                "failed",
                "检测失败",
                AutoCheck,
            ),
            (
                500,
                r#"{"data":{"message":"room has finished"}}"#,
                "failed",
                "检测失败",
                RecordingVerification,
            ),
        ];
        for (status, body, expected, conclusion, source) in cases {
            let (dir, parser, _) = diagnostic_parser(true);
            let (base, server) = mock_server(vec![
                mock_response(200, "{}", true),
                mock_response(status, body, false),
            ])
            .await;
            let result = parser
                .parse_with_endpoints(
                    "https://live.douyin.com/123",
                    &Default::default(),
                    source,
                    &base,
                    &format!("{base}/room"),
                )
                .await;
            match expected {
                "live" => assert!(result.unwrap().is_live),
                "offline" => assert!(!result.unwrap().is_live),
                _ => {
                    let error = result.unwrap_err();
                    assert_eq!(error.is_rate_limited(), status == 429);
                    if status != 200 {
                        assert!(error.to_string().contains(&status.to_string()));
                    }
                }
            }
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].starts_with("GET /room?aid=6383"));
            let records = api_records(&dir);
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record["http_status"], status);
            assert_eq!(record["source"], source.label());
            assert_eq!(record["platform_room_id"], "123");
            assert_eq!(record["attempt"], 1);
            assert_eq!(record["result"], expected);
            assert_eq!(record["conclusion"], conclusion);
            let start =
                chrono::DateTime::parse_from_rfc3339(record["started_at"].as_str().unwrap())
                    .unwrap();
            let end = chrono::DateTime::parse_from_rfc3339(record["finished_at"].as_str().unwrap())
                .unwrap();
            assert!(end >= start);
            match serde_json::from_str::<Value>(body) {
                Ok(response) => {
                    assert_eq!(record["response"], response);
                    assert_eq!(record["response_format"], "json");
                }
                Err(_) => {
                    assert_eq!(record["response"], body);
                    assert_eq!(record["response_format"], "text");
                }
            }
        }
    }

    #[tokio::test]
    async fn session_retry_has_separate_records_and_keeps_original_http_error_on_body_failure() {
        for recover in [true, false] {
            let (dir, parser, _) = diagnostic_parser(true);
            let broken =
                "HTTP/1.1 444 Rejected\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort"
                    .to_string();
            let finished = r#"{"data":{"message":"room has finished"}}"#;
            let (base, server) = mock_server(vec![
                mock_response(200, "{}", true),
                broken.clone(),
                mock_response(200, "{}", true),
                if recover {
                    mock_response(200, finished, false)
                } else {
                    broken
                },
            ])
            .await;
            let result = parser
                .parse_with_endpoints(
                    "https://live.douyin.com/123",
                    &Default::default(),
                    super::RequestSource::RecordingVerification,
                    &base,
                    &format!("{base}/room"),
                )
                .await;
            if recover {
                assert!(!result.unwrap().is_live);
            } else {
                let error = result.unwrap_err();
                assert!(error.is_rate_limited());
                assert!(error.authentication_failed);
                assert!(error.to_string().contains("HTTP 444"));
            }
            assert_eq!(server.await.unwrap().len(), 4);
            let records = api_records(&dir);
            assert_eq!(records.len(), 2);
            assert_eq!(records[0]["attempt"], 1);
            assert_eq!(records[0]["http_status"], 444);
            assert_eq!(records[0]["result"], "failed");
            assert!(records[0]["response_read_error"]
                .as_str()
                .unwrap()
                .contains("读取响应失败"));
            assert!(records[0]["error"].as_str().unwrap().contains("HTTP 444"));
            assert_eq!(records[1]["attempt"], 2);
            assert_eq!(
                records[1]["result"],
                if recover { "offline" } else { "failed" }
            );
        }
    }

    #[tokio::test]
    async fn records_connection_and_success_body_read_failures() {
        for read_failure in [false, true] {
            let (dir, parser, _) = diagnostic_parser(true);
            let mut responses = vec![mock_response(200, "{}", true)];
            if read_failure {
                responses.push(
                    "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort"
                        .into(),
                );
            }
            let (base, server) = mock_server(responses).await;
            let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let unavailable = format!("http://{}/room", unused.local_addr().unwrap());
            drop(unused);
            let endpoint = if read_failure {
                format!("{base}/room")
            } else {
                unavailable
            };
            let result = parser
                .parse_with_endpoints(
                    "https://live.douyin.com/123",
                    &Default::default(),
                    super::RequestSource::ManualRefresh,
                    &base,
                    &endpoint,
                )
                .await;
            assert!(result.is_err());
            server.await.unwrap();
            let records = api_records(&dir);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["result"], "failed");
            assert_eq!(records[0]["response_format"], "none");
            assert_eq!(
                records[0]["http_status"],
                if read_failure {
                    json!(200)
                } else {
                    Value::Null
                }
            );
        }
    }

    #[tokio::test]
    async fn disabled_or_unwritable_api_log_does_not_change_room_result() {
        for enabled in [false, true] {
            let (dir, parser, logger) = diagnostic_parser(enabled);
            let log_path = dir.path().join("logs/douyin-api.log");
            if enabled {
                std::fs::create_dir_all(&log_path).unwrap();
            }
            let (base, server) = mock_server(vec![
                mock_response(200, "{}", true),
                mock_response(200, r#"{"data":{"data":[{"status":2}]}}"#, false),
            ])
            .await;
            let result = parser
                .parse_with_endpoints(
                    "https://live.douyin.com/123",
                    &Default::default(),
                    super::RequestSource::ManualStart,
                    &base,
                    &format!("{base}/room"),
                )
                .await;
            assert!(result.unwrap().is_live);
            assert_eq!(server.await.unwrap().len(), 2);
            if enabled {
                assert!(logger.info().api_last_error.is_some());
            } else {
                assert!(!log_path.exists());
            }
        }
    }

    #[tokio::test]
    async fn session_initialization_failure_is_logged_without_adding_a_retry() {
        let (dir, parser, _) = diagnostic_parser(true);
        let (base, server) = mock_server(vec![mock_response(403, "{}", false)]).await;
        let result = parser
            .parse_with_endpoints(
                "https://live.douyin.com/123",
                &Default::default(),
                super::RequestSource::ManualRefresh,
                &base,
                &format!("{base}/room"),
            )
            .await;
        let error = result.unwrap_err();
        assert!(error.authentication_failed);
        assert!(error.to_string().contains("HTTP 403"));
        assert_eq!(server.await.unwrap().len(), 1);
        let records = api_records(&dir);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["stage"], "session");
        assert_eq!(records[0]["result"], "failed");
        assert_eq!(records[0]["response_format"], "none");
    }

    fn parse_streams(value: Value) -> StreamUrl {
        serde_json::from_value(value).expect("deserialize sanitized stream response")
    }

    fn sdk_fixture() -> Value {
        json!({"data": {
            "origin": {"main": {"flv": "https://example.com/origin.flv"}},
            "uhd": {"main": {"flv": "https://example.com/uhd.flv"}},
            "hd": {"main": {"flv": "https://example.com/hd.flv"}},
            "sd": {"main": {"flv": "https://example.com/sd.flv"}},
            "ld": {"main": {"flv": "https://example.com/ld.flv"}}
        }})
    }

    #[test]
    fn room_finished_response_is_offline() {
        // The reported response has a business message instead of data.data.
        let body = r#"{"data":{"message":"room has finished","prompts":"直播已结束"},"extra":{"now":1791390238431}}"#;
        let info = parse_room_response(body, "123", "ORIGIN").unwrap();

        assert_eq!(info.platform, "douyin");
        assert_eq!(info.room_id, "123");
        assert!(!info.is_live);
        assert!(info.stream_url.is_empty());
        assert!(info.anchor_name.is_empty());
        assert!(info.room_title.is_empty());
        assert!(info.cover_url.is_empty());
        assert!(info.avatar_url.is_empty());
    }

    #[test]
    fn room_finished_response_preserves_saved_details_and_completes_recording() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::database::Database::new(&dir.path().join("rooms.db")).unwrap();
        let id = db
            .add_room_full(
                "douyin",
                "123",
                "测试主播",
                "测试直播间",
                "https://example.com/cover.jpg",
                "https://example.com/avatar.jpg",
                true,
            )
            .unwrap();
        let before = db.get_room(id).unwrap();
        let info = parse_room_response(
            r#"{"data":{"message":"room has finished","prompts":"直播已结束"}}"#,
            "123",
            "ORIGIN",
        )
        .unwrap();
        let updated = crate::apply_live_info_in_db(&db, id, &info).unwrap();

        assert!(!updated.is_live);
        assert_eq!(updated.anchor_name, before.anchor_name);
        assert_eq!(updated.room_title, before.room_title);
        assert_eq!(updated.cover_url, before.cover_url);
        assert_eq!(updated.avatar_url, before.avatar_url);
        let verification = if info.is_live {
            crate::LiveVerification::Live
        } else {
            crate::LiveVerification::Offline
        };
        let exit = crate::recorder::RecordingExit {
            manually_stopped: false,
            status_success: false,
            exit_code: Some(1),
            protection: None,
            forced_stop_reason: None,
            wait_error: None,
            stderr_tail: Vec::new(),
        };
        assert_eq!(
            crate::classify_recording(1024, &exit, Some(verification)),
            "completed"
        );
    }

    #[test]
    fn room_finished_message_does_not_depend_on_localized_prompt_or_status_code() {
        for response in [
            json!({"data": {"message": "room has finished"}}),
            json!({"data": {"message": "room has finished", "prompts": "Live has ended"}, "status_code": 0}),
            json!({"data": {"message": "room has finished", "prompts": "直播已结束"}, "status_code": 1}),
        ] {
            let info = parse_room_response(&response.to_string(), "123", "ORIGIN").unwrap();
            assert!(!info.is_live);
            assert!(info.stream_url.is_empty());
        }
    }

    #[test]
    fn room_response_preserves_regular_live_and_offline_details() {
        for status in [2, 4] {
            let response = json!({"data": {"data": [{
                "status": status,
                "title": "测试直播间",
                "owner": {
                    "nickname": "测试主播",
                    "avatar_thumb": {"url_list": ["https://example.com/avatar.jpg"]}
                },
                "cover": {"url_list": ["https://example.com/cover.jpg"]},
                "stream_url": {"flv_pull_url": {
                    "FULL_HD1": "https://example.com/blue.flv",
                    "HD1": "https://example.com/hd.flv"
                }}
            }]}});
            let info = parse_room_response(&response.to_string(), "123", "HD1").unwrap();

            assert_eq!(info.is_live, status == 2);
            assert_eq!(info.anchor_name, "测试主播");
            assert_eq!(info.room_title, "测试直播间");
            assert_eq!(info.avatar_url, "https://example.com/avatar.jpg");
            assert_eq!(info.cover_url, "https://example.com/cover.jpg");
            assert_eq!(info.stream_url, "https://example.com/hd.flv");
        }
    }

    #[test]
    fn room_response_does_not_treat_unknown_errors_or_empty_data_as_offline() {
        for response in [
            json!({}),
            json!({"data": null}),
            json!({"data": {}}),
            json!({"data": {"data": []}}),
            json!({"data": {"data": null}}),
            json!({"data": {"data": [{}]}}),
            json!({"data": {"data": [{"status": null}]}}),
            json!({"data": {"data": [{"status": 0}]}}),
            json!({"data": {"data": [{"status": 99}]}}),
            json!({"data": {"data": [{"status": "invalid"}]}}),
            json!({"data": {"message": "need login", "prompts": "请先登录"}}),
            json!({"data": {"message": "too many requests", "prompts": "请求过于频繁"}}),
            json!({"data": {"message": "room not found"}}),
            json!({"data": {"message": "cannot confirm whether room has finished"}}),
            json!({"data": {"prompts": "直播已结束"}}),
            json!({"data": {}, "message": "room has finished"}),
        ] {
            assert!(
                parse_room_response(&response.to_string(), "123", "ORIGIN").is_err(),
                "unexpected offline result for {response}"
            );
        }
        for body in [
            "",
            "<html>error</html>",
            r#"{"data":{"message":"room has finished"}"#,
        ] {
            assert!(parse_room_response(body, "123", "ORIGIN").is_err());
        }
    }

    #[test]
    fn selects_all_five_sdk_tiers_from_string_or_object() {
        let sdk_data = sdk_fixture();
        for data in [sdk_data.clone(), Value::String(sdk_data.to_string())] {
            let streams = parse_streams(json!({
                "live_core_sdk_data": {"pull_data": {"stream_data": data}},
                "flv_pull_url": {"FULL_HD1": "https://example.com/legacy-blue.flv"}
            }));
            for (quality, expected) in [
                ("ORIGIN", "https://example.com/origin.flv"),
                ("FULL_HD1", "https://example.com/uhd.flv"),
                ("HD1", "https://example.com/hd.flv"),
                ("SD2", "https://example.com/sd.flv"),
                ("SD1", "https://example.com/ld.flv"),
            ] {
                assert_eq!(
                    get_best_stream_url(&streams, quality),
                    expected,
                    "{quality}"
                );
            }
        }
    }

    #[test]
    fn preserves_legacy_tiers_and_falls_back_from_origin() {
        for transport in ["flv_pull_url", "hls_pull_url_map"] {
            let streams = parse_streams(json!({transport: {
                "FULL_HD1": "https://example.com/blue",
                "HD1": "https://example.com/super",
                "SD2": "https://example.com/high",
                "SD1": "https://example.com/standard"
            }}));
            for (quality, expected) in [
                ("ORIGIN", "https://example.com/blue"),
                ("FULL_HD1", "https://example.com/blue"),
                ("HD1", "https://example.com/super"),
                ("SD2", "https://example.com/high"),
                ("SD1", "https://example.com/standard"),
            ] {
                let (url, spec) = streams.select(quality, super::VideoCodecPreference::Auto);
                assert_eq!(url, expected, "{transport}/{quality}");
                assert_eq!(spec.highest_tier, Some("FULL_HD1"));
                assert_eq!(
                    spec.selected_tier(),
                    Some(if quality == "ORIGIN" {
                        "FULL_HD1"
                    } else {
                        quality
                    })
                );
            }
        }
    }

    #[test]
    fn follows_fallback_order_for_every_available_tier_combination() {
        let tiers = ["origin", "uhd", "hd", "sd", "ld"];
        let orders = [
            ("ORIGIN", ["origin", "uhd", "hd", "sd", "ld"]),
            ("FULL_HD1", ["uhd", "hd", "sd", "ld", "origin"]),
            ("HD1", ["hd", "sd", "ld", "uhd", "origin"]),
            ("SD2", ["sd", "ld", "hd", "uhd", "origin"]),
            ("SD1", ["ld", "sd", "hd", "uhd", "origin"]),
        ];
        for mask in 0..32 {
            let mut data = sdk_fixture();
            let available = data["data"].as_object_mut().unwrap();
            for (index, tier) in tiers.iter().enumerate() {
                if mask & (1 << index) == 0 {
                    available.remove(*tier);
                }
            }
            for (quality, order) in orders {
                let selected = order.iter().find(|tier| data["data"].get(**tier).is_some());
                let expected = selected
                    .map(|tier| format!("https://example.com/{tier}.flv"))
                    .unwrap_or_default();
                let streams = parse_streams(json!({
                    "live_core_sdk_data": {"pull_data": {"stream_data": data}}
                }));
                let (url, spec) = streams.select(quality, super::VideoCodecPreference::Auto);
                assert_eq!(url, expected, "mask={mask}, {quality}");
                let code = |key: &&str| orders[tiers.iter().position(|t| t == key).unwrap()].0;
                assert_eq!(spec.selected_tier(), selected.map(code));
                assert_eq!(
                    spec.highest_tier,
                    tiers
                        .iter()
                        .find(|key| data["data"].get(**key).is_some())
                        .map(code)
                );
            }
        }
    }

    #[test]
    fn exhausts_same_tier_sources_before_using_lower_quality() {
        let mut response = json!({
            "live_core_sdk_data": {"pull_data": {"stream_data": {"data": {
                "hd": {"main": {
                    "flv": "https://example.com/sdk-hd.flv",
                    "hls": "https://example.com/sdk-hd.m3u8"
                }},
                "sd": {"main": {"flv": "https://example.com/sdk-sd.flv"}}
            }}}},
            "flv_pull_url": {"HD1": "https://example.com/legacy-hd.flv"},
            "hls_pull_url_map": {"HD1": "https://example.com/legacy-hd.m3u8"}
        });
        for (field, expected) in [
            (
                "/live_core_sdk_data/pull_data/stream_data/data/hd/main/flv",
                "https://example.com/sdk-hd.flv",
            ),
            (
                "/live_core_sdk_data/pull_data/stream_data/data/hd/main/hls",
                "https://example.com/sdk-hd.m3u8",
            ),
            ("/flv_pull_url/HD1", "https://example.com/legacy-hd.flv"),
            (
                "/hls_pull_url_map/HD1",
                "https://example.com/legacy-hd.m3u8",
            ),
        ] {
            assert_eq!(
                get_best_stream_url(&parse_streams(response.clone()), "HD1"),
                expected
            );
            *response.pointer_mut(field).unwrap() = json!(" \t");
        }
        assert_eq!(
            get_best_stream_url(&parse_streams(response), "HD1"),
            "https://example.com/sdk-sd.flv"
        );
    }

    #[test]
    fn malformed_sdk_data_does_not_block_legacy_streams() {
        for sdk in [
            Value::Null,
            json!("unexpected SDK type"),
            json!({"pull_data": []}),
            json!({"pull_data": {"stream_data": "{broken json"}}),
            json!({"pull_data": {"stream_data": 42}}),
            json!({"pull_data": {"stream_data": "null"}}),
            json!({"pull_data": {"stream_data": {"data": {"hd": {"main": {"flv": {}, "hls": null}}}}}}),
        ] {
            let streams = parse_streams(json!({
                "live_core_sdk_data": sdk,
                "hls_pull_url_map": {"HD1": "https://example.com/legacy.m3u8"}
            }));
            assert_eq!(
                get_best_stream_url(&streams, "HD1"),
                "https://example.com/legacy.m3u8"
            );
        }
    }

    #[test]
    fn ignores_empty_urls_and_internal_sdk_tiers() {
        let streams = parse_streams(json!({
            "live_core_sdk_data": {"pull_data": {"stream_data": {"data": {
                "origin": {"main": {"flv": "", "hls": "  "}},
                "hd": {"main": {"flv": false}},
                "md": {"main": {"flv": "https://example.com/internal-low.flv"}},
                "ao": {"main": {"flv": "https://example.com/audio.flv"}}
            }}}},
            "flv_pull_url": {"FULL_HD1": null, "SD2": ""},
            "hls_pull_url_map": {"SD1": "\t"}
        }));
        assert!(get_best_stream_url(&streams, "ORIGIN").is_empty());
        assert!(get_best_stream_url(&parse_streams(json!({})), "HD1").is_empty());
    }

    #[test]
    fn empty_and_unknown_preferences_use_origin() {
        let streams = parse_streams(json!({
            "live_core_sdk_data": {"pull_data": {"stream_data": sdk_fixture()}}
        }));
        for preference in ["", " \t\n", "invalid-quality"] {
            assert_eq!(
                get_best_stream_url(&streams, preference),
                "https://example.com/origin.flv"
            );
        }
    }

    #[test]
    fn treats_http_444_as_a_rejected_session_and_rate_limit() {
        let status = reqwest::StatusCode::from_u16(DOUYIN_SESSION_REJECTED_STATUS)
            .expect("444 is a representable HTTP status");
        let error = ParseError::http(status);

        assert!(error.authentication_failed);
        assert!(error.is_rate_limited());
        assert!(should_refresh_session(&error, 0));
        assert!(!should_refresh_session(&error, 1));
        assert_eq!(error.to_string(), "抖音 API 拒绝了当前会话: HTTP 444");
    }

    #[tokio::test]
    async fn legacy_cookie_is_never_sent_even_after_session_refresh() {
        let settings =
            serde_json::from_str(r#"{"cookie":"ttwid=stale; sessionid=legacy; __ac_nonce=old"}"#)
                .unwrap();
        let (base, server) = mock_server(vec![
            mock_response(200, "{}", true),
            mock_response(444, "", false),
            mock_response(200, "{}", true).replace("test-session", "new-session"),
            mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
        ])
        .await;
        let info = super::DouyinParser::new()
            .parse_with_endpoints(
                "https://live.douyin.com/123",
                &settings,
                super::RequestSource::AutoCheck,
                &base,
                &base,
            )
            .await
            .unwrap();
        assert!(!info.is_live);
        let calls = server.await.unwrap();
        assert_eq!(calls.len(), 4);
        for (request, expected) in calls.iter().zip([
            None,
            Some("ttwid=test-session"),
            None,
            Some("ttwid=new-session"),
        ]) {
            let mut cookies = request.lines().filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("cookie").then(|| value.trim())
            });
            assert_eq!(cookies.next(), expected);
            assert_eq!(cookies.next(), None);
        }
    }
}
