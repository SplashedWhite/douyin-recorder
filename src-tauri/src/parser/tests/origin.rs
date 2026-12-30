use super::{api_records, diagnostic_parser, mock_response, mock_server, parse_room_response};
use crate::parser::{AppSettings, DouyinParser, LiveInfo, QualityDiagnostics, RequestSource};
use crate::recovery::Recoveries;
use crate::settings::VideoCodecPreference::{self, Auto, H264Only, PreferH265};
use serde_json::{json, Value};
use std::time::Duration;

const ROOM: &str = "https://live.douyin.com/123";

fn guest(name: &str) -> String {
    mock_response(200, "{}", true).replace("test-session", name)
}

fn live(resolution: &str, url: &str) -> Value {
    json!({"data":{"data":[{
        "id_str":"456", "status":2,
        "stream_url":{
            "extra":{"width":1920, "height":1080},
            "live_core_sdk_data":{"pull_data":{
                "options":{"qualities":[{"sdk_key":"origin","resolution":resolution,"fps":30}]},
                "stream_data":{"data":{"origin":{"main":{"flv":url}}}}
            }}
        }
    }]}})
}

fn reply(resolution: &str, url: &str) -> String {
    mock_response(200, &live(resolution, url).to_string(), false)
}

fn dual_stream(avc: &str, hevc: &str) -> Value {
    let mut body = live(avc, "primary.flv");
    let primary = &mut body["data"]["data"][0]["stream_url"];
    primary["extra"] = json!({"width":1440,"height":1088});
    primary["live_core_sdk_data"]["pull_data"]["options"]["qualities"][0]["v_codec"] = json!("264");
    let params = json!({"resolution":hevc,"VCodec":"h265","fps":22,"vbitrate":2748000});
    let data =
        json!({"data":{"origin":{"main":{"flv":"alternate.flv","sdk_params":params.to_string()}}}});
    body["data"]["web_stream_url"] = json!({
        "live_core_sdk_data":{"pull_data":{"stream_data":data.to_string()}}
    });
    body
}

#[tokio::test]
async fn dual_stream_selects_higher_resolution_without_a_second_guest() {
    let body = dual_stream("952x720", "1440x1080");
    let (base, server) = mock_server(vec![
        guest("a"),
        mock_response(200, &body.to_string(), false),
    ])
    .await;
    let info = check(&DouyinParser::new(), &base, RequestSource::ManualStart).await;
    assert_eq!(info.stream_url, "alternate.flv");
    assert_eq!(info.quality_rechecks, 0);
    let q = serde_json::to_value(info.stream_quality).unwrap();
    assert_eq!(q["resolution"], json!({"width":1440,"height":1080}));
    assert_eq!(q["source"]["height"], 1088);
    assert_eq!(q["stream_field"], "web_stream_url");
    assert_eq!(q["codec"], "hevc");
    let diagnostics = info.diagnostics.unwrap();
    assert_eq!(diagnostics.rounds.len(), 1);
    assert!(diagnostics.stop_reason.contains("超过 720"));
    let round = &diagnostics.rounds[0];
    assert_eq!(round.reason, "分辨率更高");
    assert_eq!(round.codec.as_deref(), Some("hevc"));
    assert_eq!(
        round.codec_resolutions,
        info.stream_quality.codec_resolutions
    );
    let calls = server.await.unwrap();
    assert!(calls[1].contains("&is_need_double_stream=true"));
}

#[test]
fn preserves_standard_stream_for_ties_or_unknown_dimensions() {
    for (avc, hevc, quality) in [
        ("1440x1080", "1440x1080", "ORIGIN"),
        ("960x720", "960x720", "ORIGIN"),
        ("1440x1080", "960x720", "ORIGIN"),
        ("", "1440x1080", "ORIGIN"),
        ("960x720", "", "ORIGIN"),
    ] {
        let body = dual_stream(avc, hevc);
        let info = parse_room_response(&body.to_string(), "123", quality).unwrap();
        assert_eq!(info.stream_url, "primary.flv");
        assert_eq!(
            serde_json::to_value(info.stream_quality).unwrap()["codec"],
            "h264"
        );
    }
    for malformed in [
        json!(12),
        json!([]),
        json!({"live_core_sdk_data":{"pull_data":{"stream_data":"broken"}}}),
    ] {
        let mut body = live("960x720", "primary.flv");
        body["data"]["web_stream_url"] = malformed;
        assert_eq!(
            parse_room_response(&body.to_string(), "123", "ORIGIN")
                .unwrap()
                .stream_url,
            "primary.flv"
        );
    }
}

#[tokio::test]
async fn refresh_after_rejection_does_not_add_a_quality_round() {
    let (dir, parser, _) = diagnostic_parser(true);
    let (base, server) = mock_server(vec![
        guest("old"),
        mock_response(444, "", false),
        guest("renewed"),
        reply("1920x1080", "second"),
    ])
    .await;
    let info = check(&parser, &base, RequestSource::ManualStart).await;
    let diagnostics = info.diagnostics.unwrap();
    assert_eq!(diagnostics.rounds.len(), 1);
    let round = &diagnostics.rounds[0];
    assert_eq!(round.session_source, "鉴权刷新");
    let logs = api_records(&dir);
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0]["http_status"], 444);
    assert_eq!(logs[1]["request_id"], round.request_id);
    assert_ne!(
        logs[0]["round"]["session_id"],
        logs[1]["round"]["session_id"]
    );
    assert_eq!(server.await.unwrap().len(), 4);
}

fn select_codec(body: &Value, quality: &str, preference: VideoCodecPreference) -> LiveInfo {
    crate::parser::parse_room_response_with_conclusion(
        &body.to_string(),
        "123",
        quality,
        preference,
    )
    .unwrap()
    .0
}

#[test]
fn codec_maxima_include_unselected_tiers_and_follow_codec_metadata() {
    let mut body = dual_stream("1088x1920", "720x1270");
    let data = &mut body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]
        ["stream_data"]["data"];
    data["hd"] = json!({"main":{"flv":"selected.flv","sdk_params":{"VCodec":"avc1","resolution":"720x1280"}}});
    data["uhd"] =
        json!({"main":{"hls":"other.m3u8","sdk_params":{"VCodec":"hvc1","resolution":"900x1600"}}});
    data["sd"] =
        json!({"main":{"flv":"  ","sdk_params":{"VCodec":"h265","resolution":"3840x2160"}}});

    for swap in [false, true] {
        if swap {
            let web = body["data"]["web_stream_url"].take();
            body["data"]["web_stream_url"] = body["data"]["data"][0]["stream_url"].take();
            body["data"]["data"][0]["stream_url"] = web;
        }
        let info = select_codec(&body, "HD1", Auto);
        assert_eq!(info.stream_url, "selected.flv");
        assert_eq!(info.stream_quality.selected_tier(), Some("HD1"));
        assert_eq!(
            json!(info.stream_quality.codec_resolutions),
            json!({
                "h264":{"known":{"width":1088,"height":1920}},
                "h265":{"known":{"width":900,"height":1600}}
            })
        );
    }
}

#[test]
fn codec_maxima_distinguish_absent_codec_from_unknown_resolution() {
    let mut body = dual_stream("", "bad");
    body["data"]["web_stream_url"] = Value::Null;
    let info = select_codec(&body, "ORIGIN", Auto);
    assert_eq!(
        json!(info.stream_quality.codec_resolutions),
        json!({"h264":"unknown", "h265":"not_provided", "h264_origin_unmarked":true})
    );
    let data = &mut body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]
        ["stream_data"]["data"];
    data["hd"] =
        json!({"main":{"flv":"known","sdk_params":{"VCodec":264,"resolution":"1280x720"}}});
    data["sd"] = json!({"main":{"flv":"missing-codec","sdk_params":{"resolution":"3840x2160"}}});
    let info = select_codec(&body, "ORIGIN", Auto);
    assert_eq!(info.stream_url, "primary.flv");
    assert_eq!(
        json!(info.stream_quality.codec_resolutions),
        json!({"h264":{"known":{"width":1280,"height":720}}, "h265":"not_provided",
            "h264_origin_unmarked":true})
    );
}

fn unmarked_avc(hevc: &str) -> Value {
    let mut body = dual_stream("", hevc);
    let group = &mut body["data"]["data"][0]["stream_url"];
    group["extra"] = json!({"width":1920,"height":1080});
    let data = &mut group["live_core_sdk_data"]["pull_data"]["stream_data"]["data"];
    data["origin"]["main"]["sdk_params"] =
        json!({"VCodec":"h264","resolution":"","vbitrate":5720000,"fps":60})
            .to_string()
            .into();
    data["hd"] =
        json!({"main":{"flv":"hd.flv","sdk_params":{"VCodec":264,"resolution":"1280x720"}}});
    body
}

#[tokio::test]
async fn unmarked_avc_origin_keeps_its_note_even_when_source_hevc_wins() {
    let body = unmarked_avc("1920x1080");
    for (video_codec, expected) in [
        (Auto, "primary.flv"),
        (PreferH265, "alternate.flv"),
        (H264Only, "primary.flv"),
    ] {
        let (base, server) = mock_server(vec![
            guest("a"),
            mock_response(200, &body.to_string(), false),
        ])
        .await;
        let settings = AppSettings {
            video_codec,
            ..Default::default()
        };
        let info = DouyinParser::new()
            .parse_with_endpoints(ROOM, &settings, RequestSource::ManualStart, &base, &base)
            .await
            .unwrap();
        assert_eq!(info.stream_url, expected);
        assert_eq!(info.quality_rechecks, 0);
        assert_eq!(server.await.unwrap().len(), 2);
        let diagnostics = info.diagnostics.as_ref().unwrap();
        assert_eq!(diagnostics.rounds.len(), 1);
        let round = &diagnostics.rounds[0];
        assert_eq!(round.selected_tier.as_deref(), Some("ORIGIN"));
        assert!(round.codec_resolutions.h264_origin_unmarked);
        assert!(!round.codec_resolutions.h265_origin_unmarked);
        assert_eq!(
            json!(round.codec_resolutions)["h264"]["known"]["height"],
            720
        );
        assert_eq!(
            round.codec_resolutions,
            info.stream_quality.codec_resolutions
        );
        if video_codec == PreferH265 {
            assert_eq!(round.codec.as_deref(), Some("hevc"));
            assert_eq!(round.resolution, info.stream_quality.source);
            assert!(round.reason.contains("按偏好选用"));
            assert!(diagnostics.stop_reason.contains("已达到主播推流分辨率"));
        } else {
            assert_eq!(round.codec.as_deref(), Some("h264"));
            assert_eq!(round.resolution, None);
        }
    }
}

#[test]
fn unknown_avc_size_only_yields_to_a_confirmed_full_size_hevc_origin() {
    for hevc in ["1280x720", "1440x1080", "", "bad"] {
        assert_eq!(
            select_codec(&unmarked_avc(hevc), "ORIGIN", PreferH265).stream_url,
            "primary.flv"
        );
    }
    let mut body = unmarked_avc("1080x1920");
    assert_eq!(
        select_codec(&body, "ORIGIN", PreferH265).stream_url,
        "alternate.flv"
    );
    body["data"]["data"][0]["stream_url"]["extra"] = Value::Null;
    assert_eq!(
        select_codec(&body, "ORIGIN", PreferH265).stream_url,
        "primary.flv"
    );
    body["data"]["web_stream_url"]["extra"] = json!({"width":1080,"height":1920});
    assert_eq!(
        select_codec(&body, "ORIGIN", PreferH265).stream_url,
        "alternate.flv"
    );

    let mut body = unmarked_avc("1920x1080");
    let web = &mut body["data"]["web_stream_url"]["live_core_sdk_data"]["pull_data"]["stream_data"];
    *web = json!({"data":{"hd":{"main":{"flv":"fallback.flv","sdk_params":{"VCodec":265,"resolution":"1920x1080"}}}}});
    assert_eq!(
        select_codec(&body, "ORIGIN", PreferH265).stream_url,
        "primary.flv"
    );
    assert_eq!(
        select_codec(&body, "HD1", PreferH265).stream_url,
        "fallback.flv"
    );
}

#[test]
fn origin_mark_requires_a_real_address_and_checks_both_sources_of_dimensions() {
    let mut body = unmarked_avc("");
    let group = &mut body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"];
    group["options"]["qualities"][0]["resolution"] = json!("1920x1080");
    let offers = select_codec(&body, "ORIGIN", Auto)
        .stream_quality
        .codec_resolutions;
    assert!(!offers.h264_origin_unmarked);
    assert!(offers.h265_origin_unmarked);
    let group = &mut body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"];
    group["stream_data"]["data"]["origin"]["main"]["flv"] = json!(" ");
    group["options"]["qualities"][0]["resolution"] = json!("");
    let offers = select_codec(&body, "ORIGIN", Auto)
        .stream_quality
        .codec_resolutions;
    assert!(!offers.h264_origin_unmarked);
    let old: crate::parser::CodecResolutions = serde_json::from_value(json!({
        "h264": {"known":{"width":1280,"height":720}}, "h265":"unknown"
    }))
    .unwrap();
    assert!(!old.h264_origin_unmarked && !old.h265_origin_unmarked);
}

#[tokio::test]
async fn only_the_affected_round_and_aggregate_keep_the_origin_mark() {
    let mut middle = unmarked_avc("960x720");
    middle["data"]["data"][0]["stream_url"]["extra"] = json!({"width":1440,"height":1088});
    let (base, server) = mock_server(vec![
        guest("a"),
        mock_response(200, &dual_stream("960x720", "960x720").to_string(), false),
        guest("b"),
        mock_response(200, &middle.to_string(), false),
        guest("c"),
        mock_response(200, &dual_stream("1440x1088", "960x720").to_string(), false),
    ])
    .await;
    let info = check(&DouyinParser::new(), &base, RequestSource::ManualStart).await;
    let diag = info.diagnostics.as_ref().unwrap();
    assert_eq!(diag.selected_round, 3);
    assert_eq!(
        diag.rounds
            .iter()
            .map(|r| r.codec_resolutions.h264_origin_unmarked)
            .collect::<Vec<_>>(),
        [false, true, false]
    );
    assert!(info.stream_quality.codec_resolutions.h264_origin_unmarked);
    assert_eq!(server.await.unwrap().len(), 6);
}

#[tokio::test]
async fn codec_maxima_survive_winning_and_losing_rechecks_for_the_same_broadcast() {
    for changed in [false, true] {
        let mut last = dual_stream("1088x1920", "720x1270");
        if changed {
            last["data"]["data"][0]["id_str"] = json!("different");
        }
        let (base, server) = mock_server(vec![
            guest("a"),
            mock_response(200, &dual_stream("720x1280", "540x960").to_string(), false),
            guest("b"),
            mock_response(200, &dual_stream("720x1270", "720x1270").to_string(), false),
            guest("c"),
            mock_response(200, &last.to_string(), false),
        ])
        .await;
        let info = check(&DouyinParser::new(), &base, RequestSource::ManualStart).await;
        let offers = json!(info.stream_quality.codec_resolutions);
        let expected = if changed { (720, 1280) } else { (1088, 1920) };
        assert_eq!(
            offers["h264"]["known"],
            json!({"width":expected.0,"height":expected.1})
        );
        assert_eq!(offers["h265"]["known"], json!({"width":720,"height":1270}));
        assert_eq!(info.quality_rechecks, 2);
        assert_eq!(server.await.unwrap().len(), 6);
    }
}

#[test]
fn codec_breaks_resolution_ties_even_when_primary_already_matches_the_source() {
    let mut same = dual_stream("1440x1080", "1440x1080");
    same["data"]["data"][0]["stream_url"]["extra"]["height"] = json!(1080);
    for (preference, winner) in [
        (Auto, "primary.flv"),
        (PreferH265, "alternate.flv"),
        (H264Only, "primary.flv"),
    ] {
        assert_eq!(select_codec(&same, "ORIGIN", preference).stream_url, winner);
    }
    let reversed = same["data"]["web_stream_url"].take();
    same["data"]["web_stream_url"] = same["data"]["data"][0]["stream_url"].take();
    same["data"]["data"][0]["stream_url"] = reversed;
    assert_eq!(
        select_codec(&same, "ORIGIN", Auto).stream_url,
        "primary.flv"
    );
    assert_eq!(
        select_codec(&same, "ORIGIN", PreferH265).stream_url,
        "alternate.flv"
    );
    for preference in [Auto, PreferH265] {
        assert_eq!(
            select_codec(&dual_stream("1440x1080", "960x720"), "ORIGIN", preference).stream_url,
            "primary.flv"
        );
        assert_eq!(
            select_codec(&dual_stream("960x720", "1440x1080"), "ORIGIN", preference).stream_url,
            "alternate.flv"
        );
    }
}

#[test]
fn requested_tier_wins_before_fallback_and_legacy_urls_reuse_matching_codec_metadata() {
    let mut body = dual_stream("1440x1080", "1440x1080");
    let primary = &mut body["data"]["data"][0]["stream_url"];
    primary["flv_pull_url"] = json!({"FULL_HD1":"primary.flv"});
    let data = &mut primary["live_core_sdk_data"]["pull_data"]["stream_data"]["data"];
    data["hd"] =
        json!({"main":{"flv":"hd.flv","sdk_params":{"VCodec":"avc1","resolution":"960x720"}}});
    assert_eq!(select_codec(&body, "HD1", PreferH265).stream_url, "hd.flv");
    let aliased = select_codec(&body, "FULL_HD1", H264Only);
    assert_eq!(aliased.stream_url, "primary.flv");
    assert_eq!(aliased.stream_quality.selected_tier(), Some("ORIGIN"));
    body["data"]["web_stream_url"]["live_core_sdk_data"]["pull_data"] = json!({
        "options":{"qualities":[{"sdk_key":"hd","resolution":"960x720","v_codec":"bytevc1"}]},
        "stream_data":{"data":{"hd":{"main":{"flv":"hd-hevc.flv"}}}}
    });
    assert_eq!(
        select_codec(&body, "HD1", PreferH265).stream_url,
        "hd-hevc.flv"
    );
    assert_eq!(select_codec(&body, "HD1", Auto).stream_url, "hd.flv");
}

#[test]
fn strict_h264_skips_hevc_and_unidentified_streams_but_can_use_lower_avc_tiers() {
    let mut body = dual_stream("1440x1080", "1440x1080");
    for name in [json!("HEVC"), json!(265), json!("av1"), Value::Null] {
        body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]["options"]
            ["qualities"][0]["v_codec"] = name;
        let info = select_codec(&body, "ORIGIN", H264Only);
        assert!(info.is_live && info.stream_url.is_empty());
        assert!(info.missing_stream_message().contains("H.264"));
    }
    body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]["stream_data"]
        ["data"]["hd"] =
        json!({"main":{"flv":"backup.flv","sdk_params":{"VCodec":264,"resolution":"960x720"}}});
    let backup = select_codec(&body, "ORIGIN", H264Only);
    assert_eq!(backup.stream_url, "backup.flv");
    assert_eq!(backup.stream_quality.selected_tier(), Some("HD1"));
    assert_eq!(backup.stream_quality.highest_tier, Some("ORIGIN"));
}

#[test]
fn highest_tier_includes_both_stream_groups_but_requires_an_address() {
    let mut body = live("1280x720", "  ");
    let fallback = json!({"flv_pull_url":{"HD1":"hd.flv", "ORIGIN":" "}});
    let higher = json!({"hls_pull_url_map":{"FULL_HD1":"blue.m3u8"}});
    for (primary, web) in [(&fallback, &higher), (&higher, &fallback)] {
        body["data"]["data"][0]["stream_url"] = primary.clone();
        body["data"]["web_stream_url"] = web.clone();
        let info = select_codec(&body, "HD1", Auto);
        assert_eq!(info.stream_url, "hd.flv");
        assert_eq!(info.stream_quality.selected_tier(), Some("HD1"));
        assert_eq!(info.stream_quality.highest_tier, Some("FULL_HD1"));
    }
    let mut body = live("1920x1080", " ");
    body["data"]["data"][0]["stream_url"]["flv_pull_url"] = fallback["flv_pull_url"].clone();
    let info = select_codec(&body, "ORIGIN", Auto);
    assert_eq!(info.stream_quality.selected_tier(), Some("HD1"));
    assert_eq!(info.stream_quality.highest_tier, Some("HD1"));
}

#[tokio::test]
async fn highest_tier_survives_rechecks_even_when_a_different_reply_wins() {
    let tier_reply = |key: &str, resolution: &str, url: &str| {
        let mut body = live(resolution, url);
        body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"] = json!({"stream_data":{"data":{key:{"main":{"flv":url,"sdk_params":{"resolution":resolution}}}}}});
        mock_response(200, &body.to_string(), false)
    };
    let (base, server) = mock_server(vec![
        guest("a"),
        tier_reply("hd", "1280x720", "first"),
        guest("b"),
        tier_reply("origin", "960x540", "middle"),
        guest("c"),
        tier_reply("uhd", "1920x1080", "last"),
    ])
    .await;
    let info = check(&DouyinParser::new(), &base, RequestSource::ManualStart).await;
    assert_eq!(info.stream_url, "last");
    assert_eq!(info.stream_quality.selected_tier(), Some("FULL_HD1"));
    assert_eq!(info.stream_quality.highest_tier, Some("ORIGIN"));
    assert_eq!(server.await.unwrap().len(), 6);
}

#[tokio::test]
async fn codec_preference_and_request_mode_survive_both_origin_rechecks() {
    for (video_codec, winner) in [
        (Auto, "h264-3"),
        (PreferH265, "h265-3"),
        (H264Only, "h264-3"),
    ] {
        let mut replies = Vec::new();
        for n in 1..=3 {
            let avc = if n == 3 { "1440x1080" } else { "960x720" };
            let hevc = if video_codec == H264Only {
                "1440x1080"
            } else {
                avc
            };
            let body = dual_stream(avc, hevc)
                .to_string()
                .replace("primary.flv", &format!("h264-{n}"))
                .replace("alternate.flv", &format!("h265-{n}"));
            replies.extend([
                guest(&format!("visit-{n}")),
                mock_response(200, &body, false),
            ]);
        }
        let (base, server) = mock_server(replies).await;
        let settings = AppSettings {
            video_codec,
            ..Default::default()
        };
        let info = DouyinParser::new()
            .parse_with_endpoints(ROOM, &settings, RequestSource::ManualStart, &base, &base)
            .await
            .unwrap();
        assert_eq!(info.stream_url, winner);
        assert_eq!(info.quality_rechecks, 2);
        let calls = server.await.unwrap();
        assert_eq!(calls.len(), 6);
        for call in calls.iter().skip(1).step_by(2) {
            assert_eq!(
                call.contains("is_need_double_stream=true"),
                video_codec != H264Only
            );
        }
    }
}

#[tokio::test]
async fn prefer_hevc_is_not_a_reason_to_retry_a_full_resolution_avc_stream() {
    let (base, server) = mock_server(vec![
        guest("a"),
        mock_response(200, &dual_stream("1440x1080", "960x720").to_string(), false),
    ])
    .await;
    let settings = AppSettings {
        video_codec: PreferH265,
        ..Default::default()
    };
    let info = DouyinParser::new()
        .parse_with_endpoints(ROOM, &settings, RequestSource::AutoCheck, &base, &base)
        .await
        .unwrap();
    assert_eq!(info.stream_url, "primary.flv");
    assert_eq!(info.quality_rechecks, 0);
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn successful_auth_refresh_still_allows_quality_recheck() {
    let (dir, parser, _) = diagnostic_parser(true);
    let (base, server) = mock_server(vec![
        guest("expired"),
        mock_response(444, "", false),
        guest("fresh"),
        reply("960x720", "primary.flv"),
        guest("another"),
        mock_response(200, &dual_stream("960x720", "1440x1080").to_string(), false),
    ])
    .await;
    let info = check(&parser, &base, RequestSource::AutoCheck).await;
    assert_eq!(info.stream_url, "alternate.flv");
    assert_eq!(info.quality_rechecks, 1);
    let log = api_records(&dir);
    assert_eq!(log[2]["attempt"], 3);
    assert_eq!(log[2]["quality_recheck"], 1);
    for request in server.await.unwrap().iter().skip(1).step_by(2) {
        assert!(request.contains("is_need_double_stream=true"));
    }
}

async fn check(parser: &DouyinParser, base: &str, source: RequestSource) -> LiveInfo {
    parser
        .parse_with_endpoints(
            ROOM,
            &Default::default(),
            source,
            base,
            &format!("{base}/room"),
        )
        .await
        .unwrap()
}

#[test]
fn recognizes_short_side_and_prefers_matching_sdk_parameters() {
    let mut body = live("1920x1080", "primary");
    let streams = &mut body["data"]["data"][0]["stream_url"];
    streams["extra"] = json!({"width":"1088","height":1920});
    let params = json!({"resolution":"720x1270", "fps":22, "vbitrate":4000000});
    streams["live_core_sdk_data"]["pull_data"]["stream_data"] = json!({"data":{
        "origin":{"main":{"flv":"primary", "sdk_params":params.to_string()}}
    }})
    .to_string()
    .into();
    let info = parse_room_response(&body.to_string(), "123", "ORIGIN").unwrap();
    assert!(info.stream_quality.needs_recheck());
    let quality = serde_json::to_value(info.stream_quality).unwrap();
    assert_eq!(quality["resolution"], json!({"width":720,"height":1270}));
    assert_eq!(quality["fps"], 22);
    assert_eq!(quality["bitrate"], 4000000);
    assert!(!quality.to_string().contains("primary"));
}

#[test]
fn uses_existing_higher_resolution_before_creating_another_session() {
    let mut body = live("1280x720", "origin");
    let data = &mut body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]
        ["stream_data"]["data"];
    data["uhd"] = json!({"main":{"hls":"blue","sdk_params":{"resolution":"1920x1080"}}});
    data["hd"] = json!({"main":{"flv":"hd","sdk_params":{"resolution":"1280x720"}}});
    let select =
        |body: &Value, quality| parse_room_response(&body.to_string(), "123", quality).unwrap();
    let info = select(&body, "ORIGIN");
    assert_eq!(info.stream_url, "blue");
    assert_eq!(info.stream_quality.selected_tier(), Some("FULL_HD1"));
    assert_eq!(info.stream_quality.highest_tier, Some("ORIGIN"));
    assert_eq!(select(&body, "HD1").stream_url, "hd");
    body["data"]["data"][0]["stream_url"]["live_core_sdk_data"]["pull_data"]["options"] =
        Value::Null;
    assert_eq!(select(&body, "ORIGIN").stream_url, "origin");
}

#[tokio::test]
async fn promotes_the_best_guest_and_reuses_it_without_more_checks() {
    for source in [RequestSource::ManualStart, RequestSource::AutoCheck] {
        let (dir, parser, _) = diagnostic_parser(true);
        let (base, server) = mock_server(vec![
            guest("guest-a"),
            reply("1280x720", "first"),
            guest("guest-b"),
            reply("1920x1080", "second"),
            reply("1920x1080", "next"),
        ])
        .await;
        let info = check(&parser, &base, source).await;
        assert_eq!(info.stream_url, "second");
        assert_eq!(info.quality_rechecks, 1);
        let next = check(&parser, &base, source).await;
        assert_eq!(next.stream_url, "next");
        assert_eq!(next.quality_rechecks, 0);
        let calls = server.await.unwrap();
        assert!(calls[1].contains("ttwid=guest-a"));
        assert!(!calls[2].contains("ttwid="));
        assert!(calls[3].contains("ttwid=guest-b") && calls[4].contains("ttwid=guest-b"));
        let logs = api_records(&dir);
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[1]["quality_recheck"], 1);
        let diag = info.diagnostics.unwrap();
        assert!(diag.cache_updated);
        assert_eq!(diag.selected_round, 2);
        assert_eq!(diag.rounds.len(), 2);
        let reused = &next.diagnostics.as_ref().unwrap().rounds[0];
        assert_eq!(reused.session_source, "复用缓存");
        assert_ne!(diag.rounds[0].session_id, reused.session_id);
        assert_eq!(diag.rounds[1].session_id, reused.session_id);
        assert_eq!(diag.rounds[1].session_created_at, reused.session_created_at);
        assert_eq!(logs[1]["request_id"], diag.rounds[1].request_id);
        assert_eq!(logs[1]["round"]["session_id"], json!(reused.session_id));
        assert_ne!(logs[2]["request_id"], logs[1]["request_id"]);
        assert!(!dir.path().join("logs/douyin-api-raw.log").exists());
        assert!(!format!("{logs:?}").contains("guest-"));
    }
}

#[tokio::test]
async fn stops_at_two_rechecks_and_keeps_the_best_not_the_last() {
    for (middle, last, winner, guest_id) in [
        ("1280x720", "1920x1080", "last", "c"),
        ("1600x900", "1280x720", "middle", "b"),
        ("960x540", "1280x720", "first", "a"),
        ("", "bad", "first", "a"),
    ] {
        let (base, server) = mock_server(vec![
            guest("a"),
            reply("1280x720", "first"),
            guest("b"),
            reply(middle, "middle"),
            guest("c"),
            reply(last, "last"),
        ])
        .await;
        let parser = DouyinParser::new();
        let info = check(&parser, &base, RequestSource::ManualStart).await;
        assert_eq!(info.quality_rechecks, 2);
        assert_eq!(info.stream_url, winner);
        let diag = info.diagnostics.unwrap();
        assert_eq!(diag.rounds.len(), 3);
        assert_eq!(
            diag.selected_round,
            match winner {
                "middle" => 2,
                "last" => 3,
                _ => 1,
            }
        );
        assert_eq!(diag.cache_updated, winner != "first");
        assert_eq!(
            parser.session.lock().await.as_ref().unwrap().ttwid,
            guest_id
        );
        assert_eq!(server.await.unwrap().len(), 6);
    }
}

#[tokio::test]
async fn raw_is_opt_in_and_the_same_ids_link_history_and_both_logs() {
    let (dir, parser, logger) = diagnostic_parser(true);
    logger.apply_settings(&AppSettings {
        api_log_enabled: true,
        api_raw_log_enabled: true,
        ..Default::default()
    });
    let url = "https://cdn.example/recording.flv?sign=private-address";
    let mut body = live("1920x1080", url);
    body["data"]["data"][0]["stream_url"]["flv_pull_url"] = json!({"FULL_HD1":url});
    let body = format!(" {}\n", body);
    let guest_reply = guest("private-guest").replace(
        "Set-Cookie: ttwid=",
        "Set-Cookie: another_id=ignored-value; Path=/\r\nSet-Cookie: ttwid=",
    );
    let (base, server) = mock_server(vec![guest_reply, mock_response(200, &body, false)]).await;
    let info = check(&parser, &base, RequestSource::ManualStart).await;
    assert_eq!(server.await.unwrap().len(), 2);
    let snapshot = crate::recording_quality::RecordingQuality::new(&info);
    let history = serde_json::to_string(&snapshot).unwrap();
    let restored: crate::recording_quality::RecordingQuality =
        serde_json::from_str(&history).unwrap();
    let round = &restored.diagnostics.as_ref().unwrap().rounds[0];
    assert_eq!(round.session_id.as_ref().unwrap().len(), 12);
    assert_eq!(round.stream_id.as_ref().unwrap().len(), 12);
    logger.write(
        "INFO",
        "recording_start_requested",
        None,
        None,
        json!({"diagnostics":snapshot.diagnostics}),
    );
    let ordinary = api_records(&dir);
    let raw = std::fs::read_to_string(dir.path().join("logs/douyin-api-raw.log")).unwrap();
    assert!(!raw.contains("ignored-value"));
    let raw: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(raw["ttwid"], "private-guest");
    assert_eq!(raw["response"], body);
    assert!(raw["request_url"]
        .as_str()
        .unwrap()
        .contains("is_need_double_stream=true"));
    for entry in [&ordinary[0], &raw] {
        assert_eq!(entry["request_id"], round.request_id);
        assert_eq!(entry["issued_names"], json!(["another_id", "ttwid"]));
        assert_eq!(entry["streams"].as_array().unwrap().len(), 2);
        for item in entry["streams"].as_array().unwrap() {
            assert_eq!(item["stream_id"], json!(round.stream_id));
        }
    }
    let recorder = std::fs::read_to_string(dir.path().join("logs/recorder.log")).unwrap();
    for text in [history, recorder, serde_json::to_string(&ordinary).unwrap()] {
        assert!(text.contains(&round.request_id));
        assert!(text.contains(round.session_id.as_ref().unwrap()));
        for secret in ["private-guest", "private-address", "ignored-value"] {
            assert!(!text.contains(secret));
        }
    }
}

#[tokio::test]
async fn no_probes_when_refreshing_offline_missing_metadata_or_other_preferences() {
    use RequestSource::*;
    let low = live("952x720", "flv");
    let mut native = low.clone();
    native["data"]["data"][0]["stream_url"]["extra"] = json!({"width":1280,"height":720});
    let mut missing = low.clone();
    missing["data"]["data"][0]["stream_url"]["extra"] = Value::Null;
    let mut offline = low.clone();
    offline["data"]["data"][0]["status"] = json!(4);
    let cases = [
        (AddRoom, "ORIGIN", low.clone()),
        (ManualRefresh, "ORIGIN", low.clone()),
        (RecordingVerification, "ORIGIN", low.clone()),
        (ManualStart, "FULL_HD1", low.clone()),
        (AutoCheck, "HD1", low),
        (ManualStart, "ORIGIN", native),
        (AutoCheck, "ORIGIN", missing),
        (AutoCheck, "ORIGIN", offline),
        (ManualStart, "ORIGIN", live("", "flv")),
        (AutoCheck, "ORIGIN", live("1280x720", "")),
    ];
    let mut responses = vec![guest("initial")];
    responses.extend(
        cases
            .iter()
            .map(|(_, _, body)| mock_response(200, &body.to_string(), false)),
    );
    let (base, server) = mock_server(responses).await;
    let parser = DouyinParser::new();
    for (source, quality, _) in &cases {
        let settings = AppSettings {
            quality: quality.to_string(),
            ..Default::default()
        };
        let info = parser
            .parse_with_endpoints(ROOM, &settings, *source, &base, &base)
            .await
            .unwrap();
        assert_eq!(info.quality_rechecks, 0);
    }
    assert_eq!(server.await.unwrap().len(), cases.len() + 1);
}

#[tokio::test]
async fn optional_failures_never_discard_the_usable_url_or_replace_the_cache() {
    for failure in [
        mock_response(200, "not json", false),
        mock_response(503, "temporary", false),
        mock_response(200, r#"{"data":{"data":[{"status":4}]}}"#, false),
        reply("1920x1080", "other-broadcast").replace("456", "789"),
    ] {
        let (base, server) = mock_server(vec![
            guest("a"),
            reply("1280x720", "first"),
            guest("b"),
            failure,
        ])
        .await;
        let parser = DouyinParser::new();
        let info = check(&parser, &base, RequestSource::AutoCheck).await;
        assert_eq!(info.stream_url, "first");
        assert_eq!(info.quality_rechecks, 1);
        assert_eq!(parser.session.lock().await.as_ref().unwrap().ttwid, "a");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn optional_rate_limit_stops_rechecks_but_does_not_block_recordings() {
    for status in [401, 403, 429, 444] {
        let (base, server) = mock_server(vec![
            guest("a"),
            reply("1280x720", "first"),
            guest("b"),
            mock_response(status, "", false),
            reply("1280x720", "second"),
        ])
        .await;
        let parser = DouyinParser::new();
        let first = check(&parser, &base, RequestSource::ManualStart).await;
        assert_eq!(first.stream_url, "first");
        assert_eq!(first.quality_rechecks, 1);
        let second = check(&parser, &base, RequestSource::AutoCheck).await;
        assert_eq!(second.stream_url, "second");
        assert_eq!(second.quality_rechecks, 0);
        assert!(server.await.unwrap()[4].contains("ttwid=a"));
    }
}

#[tokio::test]
async fn recovery_rechecks_only_when_there_is_time_to_start() {
    for enough in [true, false] {
        let mut responses = vec![guest("a"), reply("1280x720", "first")];
        if enough {
            responses.extend([guest("b"), reply("1920x1080", "second")]);
        }
        let (base, server) = mock_server(responses).await;
        let registry = Recoveries::default();
        let mut ticket = registry.begin(1, 10, "manual", 120).unwrap();
        if !enough {
            ticket.deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        }
        let parser = DouyinParser::new();
        let info = parser
            .parse_bounded(
                ROOM,
                &Default::default(),
                RequestSource::RecordingVerification,
                &base,
                &base,
                Some(&mut ticket),
            )
            .await
            .unwrap();
        assert_eq!(info.stream_url, if enough { "second" } else { "first" });
        assert_eq!(info.quality_rechecks, usize::from(enough));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_stalled_guest_request_times_out_or_honors_recovery_cancellation() {
    use crate::recovery::CancelReason;
    use tokio::time::{timeout, Instant};
    for cancel in [false, true] {
        let (base, server) = mock_server(vec![guest("first"), reply("1280x720", "original")]).await;
        let parser = DouyinParser::new();
        let mut info = check(&parser, &base, RequestSource::ManualRefresh).await;
        server.await.unwrap();
        let initial = parser.session.lock().await.clone().unwrap();
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", slow.local_addr().unwrap());
        let registry = Recoveries::default();
        let mut ticket = registry.begin(1, 10, "manual", 120).unwrap();
        let id = ticket.id;
        let start = Instant::now();
        let mut diagnostics = QualityDiagnostics::default();
        let probe = parser.recheck_origin(
            &mut info,
            &mut diagnostics,
            &initial,
            RequestSource::RecordingRecovery,
            1,
            (&endpoint, &endpoint),
            Some(&mut ticket),
        );
        let (result, _socket) = tokio::join!(probe, async {
            let socket = timeout(Duration::from_secs(2), slow.accept())
                .await
                .unwrap()
                .unwrap();
            if cancel {
                registry.cancel(1, Some(id), CancelReason::User, false);
            }
            socket
        });
        if cancel {
            assert!(result.unwrap_err().to_string().contains("取消"));
        } else {
            result.unwrap();
            assert!(start.elapsed() >= Duration::from_secs(3));
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(info.stream_url, "original");
        assert_eq!(info.quality_rechecks, 1);
    }
}

#[tokio::test]
async fn delayed_start_reuses_the_winning_guest_from_another_room() {
    let (base, server) = mock_server(vec![
        guest("a"),
        reply("1280x720", "first"),
        reply("1280x720", "other"),
        guest("b"),
        reply("1920x1080", "upgraded-other"),
        reply("1920x1080", "upgraded-first"),
    ])
    .await;
    let parser = DouyinParser::new();
    let mut first = check(&parser, &base, RequestSource::ManualRefresh).await;
    let initial = parser.session.lock().await.clone().unwrap();
    let other = parser
        .parse_with_endpoints(
            "https://live.douyin.com/999",
            &Default::default(),
            RequestSource::AutoCheck,
            &base,
            &base,
        )
        .await
        .unwrap();
    assert_eq!(other.stream_url, "upgraded-other");
    parser
        .recheck_origin(
            &mut first,
            &mut QualityDiagnostics::default(),
            &initial,
            RequestSource::ManualStart,
            1,
            (&base, &base),
            None,
        )
        .await
        .unwrap();
    assert_eq!(first.stream_url, "upgraded-first");
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 6);
    assert!(requests[5].contains("web_rid=123") && requests[5].contains("ttwid=b"));
}
