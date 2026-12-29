//! Only these typed summaries can enter task history. Request secrets and
//! response text live in ApiTrace for the duration of one request.
use super::quality::{CodecResolutions, Resolution};
use super::{recovery_context, ClientSession, LiveInfo, ParseError, RequestSource, DOUYIN_UA};
use crate::recording_log::RecordingLogger;
use crate::recovery::Ticket;
use crate::settings::{normalize_quality, VideoCodecPreference};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

// Stable across restarts and log rotation. For comparison only, never for
// authentication. Exact URLs include their query strings and signatures.
fn short_id(namespace: &str, value: &str) -> String {
    let digest = Sha256::new()
        .chain_update(namespace)
        .chain_update(value)
        .finalize();
    let mut id = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(id, "{byte:02X}");
    }
    id
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct QualityRound {
    pub request_id: String,
    pub session_id: Option<String>,
    pub session_source: String,
    pub session_created_at: Option<String>,
    pub stream_id: Option<String>,
    pub elapsed_ms: u64,
    pub http_status: Option<u16>,
    pub session_http_status: Option<u16>,
    pub codec_resolutions: CodecResolutions,
    pub selected_tier: Option<String>,
    pub codec: Option<String>,
    pub resolution: Option<Resolution>,
    pub reason: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub(crate) struct QualityDiagnostics {
    pub rounds: Vec<QualityRound>,
    pub selected_round: usize,
    pub elapsed_ms: u64,
    pub cache_updated: bool,
    pub stop_reason: String,
}

impl QualityDiagnostics {
    pub(super) fn first(round: QualityRound) -> Self {
        Self {
            rounds: vec![round],
            selected_round: 1,
            elapsed_ms: 0,
            cache_updated: false,
            stop_reason: "无需复查".into(),
        }
    }
}

pub(super) struct ApiTrace {
    started_at: DateTime<Local>,
    timer: Instant,
    pub http_status: Option<u16>,
    pub session_http_status: Option<u16>,
    pub body: Option<String>,
    pub body_error: Option<String>,
    pub stage: &'static str,
    pub conclusion: &'static str,
    pub session_source: &'static str,
    issued_names: Vec<String>,
    pub read_errors: bool,
    capture: bool,
    request_id: String,
    session_id: Option<String>,
    session_created_at: Option<String>,
    proxy_used: bool,
    double_stream: bool,
    preference: Option<(String, VideoCodecPreference)>,
    api_url: Option<String>,
    raw_generation: Option<u64>,
    raw_ttwid: Option<String>,
}

impl ApiTrace {
    pub(super) fn new(logger: Option<&RecordingLogger>, recovery: bool, proxy_used: bool) -> Self {
        let started_at = Local::now();
        let capture = logger.is_some_and(RecordingLogger::api_enabled);
        Self {
            request_id: format!(
                "{:x}-{:x}",
                started_at.timestamp_micros(),
                NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
            ),
            started_at,
            timer: Instant::now(),
            http_status: None,
            session_http_status: None,
            body: None,
            body_error: None,
            stage: "session",
            conclusion: "检测失败",
            session_source: "复用缓存",
            issued_names: Vec::new(),
            read_errors: capture || recovery,
            capture,
            session_id: None,
            session_created_at: None,
            proxy_used,
            double_stream: false,
            preference: None,
            api_url: None,
            raw_generation: logger.and_then(RecordingLogger::raw_generation),
            raw_ttwid: None,
        }
    }

    pub(super) fn note_cookie_names(&mut self, headers: &reqwest::header::HeaderMap) {
        if !self.capture {
            return;
        }
        for cookie in headers.get_all("set-cookie") {
            let Some((name, _)) = cookie.to_str().ok().and_then(|s| s.split_once('=')) else {
                continue;
            };
            let name = name.trim();
            if (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                && !self.issued_names.iter().any(|n| n == name)
            {
                self.issued_names.push(name.to_owned());
            }
        }
    }

    pub(super) fn request(
        &mut self,
        session: &ClientSession,
        url: &str,
        double_stream: bool,
        quality: &str,
        codec: VideoCodecPreference,
    ) {
        self.session_id = Some(short_id("session:", &session.ttwid));
        self.session_created_at = Some(session.created_local.to_rfc3339());
        self.double_stream = double_stream;
        if self.capture {
            self.preference = Some((normalize_quality(quality).to_owned(), codec));
        }
        if self.capture && self.raw_generation.is_some() {
            self.api_url = Some(url.to_owned());
            self.raw_ttwid = Some(session.ttwid.clone());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish(
        self,
        logger: Option<&RecordingLogger>,
        room_id: &str,
        source: RequestSource,
        attempt: usize,
        recheck: Option<usize>,
        ticket: Option<&Ticket>,
        result: &Result<LiveInfo, ParseError>,
    ) -> QualityRound {
        let info = result.as_ref().ok();
        let spec = info.map(|i| i.stream_quality).unwrap_or_default();
        let stream_id = info
            .filter(|i| !i.stream_url.is_empty())
            .map(|i| short_id("stream:", &i.stream_url));
        let outcome = match result {
            Err(_) if self.stage == "session" => "会话获取失败",
            Err(_) => "请求失败",
            Ok(i) if !i.is_live => "未开播",
            Ok(_) if stream_id.is_none() => "无可用流",
            Ok(_) if recheck.is_some() => "复查成功",
            Ok(_) => "首次获取",
        };
        let round = QualityRound {
            request_id: self.request_id,
            session_id: self.session_id,
            session_source: self.session_source.into(),
            session_created_at: self.session_created_at,
            stream_id,
            elapsed_ms: self.timer.elapsed().as_millis() as u64,
            http_status: self.http_status,
            session_http_status: self.session_http_status,
            codec_resolutions: spec.codec_resolutions,
            selected_tier: spec.selected_tier().map(str::to_owned),
            codec: spec.codec.map(str::to_owned),
            resolution: spec.resolution,
            reason: spec.selection_reason.to_owned(),
            outcome: outcome.into(),
        };
        let Some(logger) = logger.filter(|l| self.capture && l.api_enabled()) else {
            return round;
        };
        let (response_format, response) = match self.body.as_deref() {
            Some(body) => match serde_json::from_str::<Value>(body) {
                Ok(value) => ("json", value),
                Err(_) => ("text", Value::String(body.to_owned())),
            },
            None => ("none", Value::Null),
        };
        let mut record = recovery_context(
            json!({
                "started_at": self.started_at.to_rfc3339(), "finished_at": Local::now().to_rfc3339(),
                "request_id": round.request_id, "platform_room_id": room_id,
                "broadcast_id": info.and_then(|i| i.broadcast_id.as_deref()),
                "source": source.label(), "attempt": attempt, "stage": self.stage,
                "session_http_status": self.session_http_status, "issued_names": self.issued_names,
                "proxy_used": self.proxy_used, "double_stream": self.double_stream,
                "requested_quality": self.preference.as_ref().map(|p| &p.0), "video_codec": self.preference.as_ref().map(|p| p.1),
                "user_agent": DOUYIN_UA, "referer": "https://live.douyin.com/",
                "http_status": self.http_status, "round": round,
                "result": match result { Ok(i) if i.is_live => "live", Ok(_) => "offline", Err(_) => "failed" },
                "conclusion": self.conclusion, "response_format": response_format,
                "streams": stream_index(&response),
            }),
            ticket,
        );
        if let Some(index) = recheck {
            record["quality_recheck"] = index.into();
        }
        if let Some(generation) = self.raw_generation {
            // Explicit allowlist: no proxy URL, client configuration, arbitrary
            // request headers, other cookie values or unsanitized local errors.
            let mut raw = record.clone();
            raw["request_url"] = self.api_url.into();
            raw["ttwid"] = self.raw_ttwid.into();
            raw["response"] = self.body.into();
            logger.write_raw(generation, &raw);
        }
        record["response"] = response;
        record["error"] = result.as_ref().err().map(ToString::to_string).into();
        record["response_read_error"] = self.body_error.into();
        logger.write_api(record);
        round
    }
}

// Match both address namespaces before the ordinary log redacts the URLs.
// Keep aliases even if selection used the SDK address instead of the legacy one.
fn stream_index(response: &Value) -> Vec<Value> {
    let mut entries = Vec::new();
    for (field, group) in [
        ("stream_url", &response["data"]["data"][0]["stream_url"]),
        ("web_stream_url", &response["data"]["web_stream_url"]),
    ] {
        let mut add = |tier: &str, transport: &str, value: &Value| {
            if let Some(url) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                entries.push(json!({"group": field, "tier": tier, "transport": transport,
                    "stream_id": short_id("stream:", url)}));
            }
        };
        for (key, transport) in [("flv_pull_url", "flv"), ("hls_pull_url_map", "hls")] {
            if let Some(urls) = group[key].as_object() {
                for (tier, url) in urls {
                    add(tier, transport, url);
                }
            }
        }
        let data = &group["live_core_sdk_data"]["pull_data"]["stream_data"];
        let parsed = data
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        if let Some(tiers) = parsed.as_ref().unwrap_or(data)["data"].as_object() {
            for (tier, spec) in tiers {
                for transport in ["flv", "hls"] {
                    add(tier, transport, &spec["main"][transport]);
                }
            }
        }
    }
    entries
}
