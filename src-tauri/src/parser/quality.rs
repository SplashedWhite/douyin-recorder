use crate::settings::{normalize_quality, VideoCodecPreference};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

// Platform order is independent of the user's fallback order and pixel count.
const QUALITIES: [(&str, &str); 5] = [
    ("ORIGIN", "origin"),
    ("FULL_HD1", "uhd"),
    ("HD1", "hd"),
    ("SD2", "sd"),
    ("SD1", "ld"),
];

#[derive(Debug, Deserialize)]
pub(super) struct StreamUrl {
    // Malformed optional metadata must never prevent use of the legacy URLs.
    extra: Option<Value>,
    flv_pull_url: Option<Value>,
    hls_pull_url_map: Option<Value>,
    live_core_sdk_data: Option<Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub(crate) fn new(width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self { width, height })
    }

    fn parse(value: &Value) -> Option<Self> {
        let (w, h) = value.as_str()?.split_once(['x', 'X', '×'])?;
        Self::new(w.trim().parse().ok()?, h.trim().parse().ok()?)
    }

    fn short(self) -> u32 {
        self.width.min(self.height)
    }

    fn rank(self) -> (u32, u32) {
        (self.short(), self.width.max(self.height))
    }

    fn covers(self, source: Self) -> bool {
        let (short, long) = self.rank();
        let (source_short, source_long) = source.rank();
        short >= source_short && long >= source_long
    }
}

// A stream can have a known codec without a usable resolution. Keep that
// distinct from a response with no stream identified as that codec.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AdvertisedResolution {
    #[default]
    NotProvided,
    Unknown,
    Known(Resolution),
}

impl AdvertisedResolution {
    fn include(&mut self, other: Self) {
        match (*self, other) {
            (Self::Known(a), Self::Known(b)) if a.rank() >= b.rank() => {}
            (Self::NotProvided, _) | (_, Self::Known(_)) => *self = other,
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CodecResolutions {
    pub h264: AdvertisedResolution,
    pub h265: AdvertisedResolution,
    // A known maximum from another tier must not hide a missing origin label.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub h264_origin_unmarked: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub h265_origin_unmarked: bool,
}

impl CodecResolutions {
    fn observe(&mut self, codec: Option<&str>, tier: &str, resolution: Option<Resolution>) {
        let (highest, unmarked) = match codec {
            Some("h264") => (&mut self.h264, &mut self.h264_origin_unmarked),
            Some("hevc") => (&mut self.h265, &mut self.h265_origin_unmarked),
            _ => return,
        };
        *unmarked |= tier == "origin" && resolution.is_none();
        highest
            .include(resolution.map_or(AdvertisedResolution::Unknown, AdvertisedResolution::Known));
    }

    fn include(&mut self, other: Self) {
        self.h264.include(other.h264);
        self.h265.include(other.h265);
        self.h264_origin_unmarked |= other.h264_origin_unmarked;
        self.h265_origin_unmarked |= other.h265_origin_unmarked;
    }
}

// Only fixed keys and numeric metadata go into the recording log. These are
// advertised stream properties, not measurements by FFmpeg.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct StreamQuality {
    pub(crate) source: Option<Resolution>,
    stream_field: &'static str,
    sdk_key: &'static str,
    pub(crate) highest_tier: Option<&'static str>,
    pub(crate) codec_resolutions: CodecResolutions,
    #[serde(skip)]
    tier_order: usize,
    pub(super) codec: Option<&'static str>,
    pub(super) resolution: Option<Resolution>,
    pub(super) selection_reason: &'static str,
    fps: Option<u32>,
    bitrate: Option<u32>,
}

impl StreamQuality {
    pub(crate) fn selected_tier(self) -> Option<&'static str> {
        QUALITIES
            .iter()
            .find_map(|&(tier, key)| (key == self.sdk_key).then_some(tier))
    }

    pub(super) fn include_offers_from(&mut self, other: Self) {
        self.codec_resolutions.include(other.codec_resolutions);
        let seen = [self.highest_tier, other.highest_tier];
        self.highest_tier = QUALITIES
            .iter()
            .find_map(|&(tier, _)| seen.contains(&Some(tier)).then_some(tier));
    }

    pub(super) fn needs_recheck(self) -> bool {
        self.source.is_some_and(|s| s.short() > 720)
            && self.resolution.is_some_and(|r| r.short() <= 720)
    }

    pub(super) fn reached_source(self) -> bool {
        matches!((self.resolution, self.source), (Some(r), Some(s)) if r.short() >= s.short())
    }

    pub(super) fn above_720(self) -> bool {
        self.resolution.is_some_and(|r| r.short() > 720)
    }

    fn matches_preference(self, preference: VideoCodecPreference) -> bool {
        self.codec
            == Some(match preference {
                VideoCodecPreference::PreferH265 => "hevc",
                VideoCodecPreference::Auto | VideoCodecPreference::H264Only => "h264",
            })
    }

    // A missing resolution is common for genuine original streams. Keep the
    // existing choice if the dimensions cannot be compared reliably.
    pub(super) fn better_than(self, other: Self, preference: VideoCodecPreference) -> bool {
        let (Some(a), Some(b)) = (self.resolution, other.resolution) else {
            return false;
        };
        let rank =
            |r: Resolution, q: Self| (r.rank(), q.matches_preference(preference), q.fps, q.bitrate);
        rank(a, self) > rank(b, other)
    }

    pub(super) fn comparison_reason(
        self,
        other: Self,
        preference: VideoCodecPreference,
    ) -> &'static str {
        if self.resolution.is_none() || other.resolution.is_none() {
            "分辨率信息不足，保留常规流"
        } else if self.resolution.map(Resolution::rank) != other.resolution.map(Resolution::rank) {
            "分辨率更高"
        } else if self.matches_preference(preference) && !other.matches_preference(preference) {
            if preference == VideoCodecPreference::Auto {
                "同分辨率，自动优先 H.264"
            } else {
                "同分辨率，符合编码偏好"
            }
        } else if self.fps != other.fps {
            "同分辨率，帧率更高或已标注"
        } else if self.bitrate != other.bitrate {
            "同分辨率，码率更高或已标注"
        } else {
            "比较结果相同，保留常规流"
        }
    }

    pub(super) fn with_source_and_offers_from(mut self, original: Self) -> Self {
        self.source = original.source.or(self.source);
        self.include_offers_from(original);
        self
    }
}

// The two fields can have different sets of tiers. Never trade a requested
// non-original tier for another tier just to match the preferred codec.
pub(super) fn select_stream(
    primary: Option<&StreamUrl>,
    web: Option<Value>,
    preferred: &str,
    video_codec: VideoCodecPreference,
) -> (String, StreamQuality) {
    let preferred = normalize_quality(preferred);
    let mut first = primary
        .map(|streams| streams.select(preferred, video_codec))
        .unwrap_or_default();
    let Some(streams) = web.and_then(|v| serde_json::from_value::<StreamUrl>(v).ok()) else {
        return first;
    };
    let (url, mut spec) = streams.select(preferred, video_codec);
    // Only override the missing-size fallback within this response. The
    // source can be supplied by the primary group alone. Do not infer the
    // size of the AVC origin from a lower tier or change cross-round ranking.
    let prefer_source_hevc = preferred == "ORIGIN"
        && video_codec == VideoCodecPreference::PreferH265
        && first.1.sdk_key == "origin"
        && first.1.codec == Some("h264")
        && first.1.resolution.is_none()
        && spec.sdk_key == "origin"
        && spec.codec == Some("hevc")
        && matches!((spec.resolution, first.1.source.or(spec.source)),
            (Some(size), Some(source)) if size.covers(source));
    let compare_tier = preferred != "ORIGIN" && spec.tier_order != first.1.tier_order;
    let better = if compare_tier {
        spec.tier_order < first.1.tier_order
    } else {
        prefer_source_hevc || spec.better_than(first.1, video_codec)
    };
    if !url.is_empty() && !first.0.is_empty() {
        let reason = if prefer_source_hevc {
            "H.265 原画达到推流分辨率，按偏好选用"
        } else if compare_tier {
            "优先匹配所选档位"
        } else if better {
            spec.comparison_reason(first.1, video_codec)
        } else {
            first.1.comparison_reason(spec, video_codec)
        };
        first.1.selection_reason = reason;
        spec.selection_reason = reason;
    }
    if !url.is_empty() && (first.0.is_empty() || better) {
        spec.stream_field = "web_stream_url";
        return (url, spec.with_source_and_offers_from(first.1));
    }
    first.1.include_offers_from(spec);
    first
}

fn codec_name(value: &Value) -> Option<&'static str> {
    match value.as_u64() {
        Some(264) => return Some("h264"),
        Some(265) => return Some("hevc"),
        _ => {}
    }
    match value.as_str()?.trim().to_ascii_lowercase().as_str() {
        "h264" | "h.264" | "264" | "avc" | "avc1" => Some("h264"),
        "h265" | "h.265" | "265" | "hevc" | "bytevc1" | "hev1" | "hvc1" => Some("hevc"),
        _ => None,
    }
}

fn number(value: &Value) -> Option<u32> {
    let n = match value {
        Value::String(text) => text.trim().parse().ok()?,
        _ => value.as_u64()?.try_into().ok()?,
    };
    (n > 0).then_some(n)
}

fn object(value: &Value) -> Option<Cow<'_, Value>> {
    match value {
        Value::String(json) => serde_json::from_str(json).ok().map(Cow::Owned),
        Value::Object(_) => Some(Cow::Borrowed(value)),
        _ => None,
    }
}

impl StreamUrl {
    pub(super) fn select(
        &self,
        preferred: &str,
        video_codec: VideoCodecPreference,
    ) -> (String, StreamQuality) {
        let preferred = normalize_quality(preferred);
        let index = QUALITIES
            .iter()
            .position(|(q, _)| *q == preferred)
            .unwrap_or(0);
        let source = self
            .extra
            .as_ref()
            .and_then(|extra| Resolution::new(number(&extra["width"])?, number(&extra["height"])?));
        let pull = self
            .live_core_sdk_data
            .as_ref()
            .map(|sdk| &sdk["pull_data"])
            .unwrap_or(&Value::Null);
        let data = object(&pull["stream_data"]);
        // Collect all offered tiers before selection can stop at the requested
        // tier. Metadata alone (or an empty URL) is not an offered stream.
        let mut codec_resolutions = CodecResolutions::default();
        let candidates = QUALITIES.map(|(quality, sdk_key)| {
            let main = data
                .as_deref()
                .map(|d| &d["data"][sdk_key]["main"])
                .unwrap_or(&Value::Null);
            let url = [
                main.get("flv"),
                main.get("hls"),
                self.flv_pull_url.as_ref().and_then(|v| v.get(quality)),
                self.hls_pull_url_map.as_ref().and_then(|v| v.get(quality)),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|url| !url.is_empty())?;
            // Douyin can put the SDK origin URL in the legacy FULL_HD1 slot
            // without providing a uhd entry. Trust only an exact URL match.
            let (main, metadata_key) = if main.get("flv").and_then(Value::as_str) == Some(url)
                || main.get("hls").and_then(Value::as_str) == Some(url)
            {
                (main, sdk_key)
            } else {
                QUALITIES
                    .iter()
                    .find_map(|&(_, key)| {
                        let other = &data.as_deref()?["data"][key]["main"];
                        (other["flv"] == url || other["hls"] == url).then_some((other, key))
                    })
                    .unwrap_or((&Value::Null, sdk_key))
            };
            let params = object(&main["sdk_params"]);
            let params = params.as_deref().unwrap_or(&Value::Null);
            let option = pull["options"]["qualities"]
                .as_array()
                .and_then(|qualities| qualities.iter().find(|q| q["sdk_key"] == metadata_key))
                .unwrap_or(&Value::Null);
            let codec = codec_name(params.get("VCodec").unwrap_or(&option["v_codec"]));
            let resolution = Resolution::parse(&params["resolution"])
                .or_else(|| Resolution::parse(&option["resolution"]));
            codec_resolutions.observe(codec, metadata_key, resolution);
            let spec = StreamQuality {
                source,
                stream_field: "stream_url",
                sdk_key: metadata_key,
                selection_reason: if video_codec == VideoCodecPreference::H264Only {
                    "仅 H.264 模式"
                } else {
                    "选择可用流"
                },
                codec,
                resolution,
                fps: number(&params["fps"]).or_else(|| number(&option["fps"])),
                bitrate: number(&params["vbitrate"]).or_else(|| number(&option["v_bit_rate"])),
                ..Default::default()
            };
            Some((url, spec))
        });
        let mut best: Option<(&str, StreamQuality)> = None;
        for (tier_order, candidate) in candidates[index..]
            .iter()
            .chain(candidates[..index].iter().rev())
            .enumerate()
        {
            let Some((url, mut spec)) = *candidate else {
                continue;
            };
            if video_codec == VideoCodecPreference::H264Only && spec.codec != Some("h264") {
                continue;
            }
            spec.tier_order = tier_order;
            // A real origin stream may omit its resolution. Keep the tier order
            // unless a higher resolution is explicitly advertised in this reply.
            if best.is_none_or(|(_, current)| {
                spec.resolution.map(Resolution::rank) > current.resolution.map(Resolution::rank)
            }) {
                best = Some((url, spec));
            }
            if preferred != "ORIGIN"
                || best.is_some_and(|(_, q)| q.resolution.is_none() || q.reached_source())
            {
                break;
            }
        }
        let (url, mut spec) = best.unwrap_or_default();
        spec.highest_tier = QUALITIES.iter().find_map(|&(tier, key)| {
            candidates
                .iter()
                .flatten()
                .any(|(_, c)| c.sdk_key == key)
                .then_some(tier)
        });
        spec.codec_resolutions = codec_resolutions;
        (url.to_owned(), spec)
    }
}
