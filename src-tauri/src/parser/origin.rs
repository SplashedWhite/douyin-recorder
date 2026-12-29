use super::{
    bounded, get_ttwid, request_room, ApiTrace, ClientSession, DouyinParser, LiveInfo, ParseError,
    QualityDiagnostics, RequestSource,
};
use crate::recovery::Ticket;
use std::{sync::Arc, time::Duration};
use tokio::time::{timeout_at, Instant};

const MAX_RECHECKS: usize = 2;
const RECHECK_BUDGET: Duration = Duration::from_secs(3);
const LIMIT_COOLDOWN: Duration = Duration::from_secs(30 * 60);

impl DouyinParser {
    // This is optional work after a successful live check. Keep the usable URL
    // throughout, and never invalidate the shared session just to try another.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn recheck_origin(
        &self,
        info: &mut LiveInfo,
        diagnostics: &mut QualityDiagnostics,
        original: &Arc<ClientSession>,
        source: RequestSource,
        prior_attempts: usize,
        (session_url, room_api_url): (&str, &str),
        mut ticket: Option<&mut Ticket>,
    ) -> Result<(), ParseError> {
        let mut deadline = Instant::now() + RECHECK_BUDGET;
        if let Some(t) = ticket.as_deref() {
            // Leave time to start FFmpeg before the recovery expires.
            deadline = deadline.min(t.deadline - Duration::from_secs(1));
            if deadline <= Instant::now() {
                diagnostics.stop_reason = "断流恢复剩余时间不足".into();
                return Ok(());
            }
        }
        let Some(mut cooldown) = bounded(ticket.as_deref_mut(), async {
            Ok(timeout_at(deadline, self.quality_cooldown.lock())
                .await
                .ok())
        })
        .await?
        else {
            diagnostics.stop_reason = "等待复查超时".into();
            return Ok(());
        };
        if cooldown.is_some_and(|until| until > Instant::now()) {
            diagnostics.stop_reason = "接口限流或鉴权失败，复查冷却中".into();
            return Ok(());
        }

        // A concurrent start may already have promoted a better session. Test
        // that session first and never overwrite a proxy change or auth refresh.
        let mut current = match self.session.try_lock() {
            Ok(cached) => cached.clone(),
            Err(_) => {
                diagnostics.stop_reason = "会话正在更新，跳过复查".into();
                return Ok(());
            }
        };
        if current.as_ref().is_none_or(|s| s.proxy != original.proxy) {
            diagnostics.stop_reason = "会话已失效或代理已变更".into();
            return Ok(());
        }
        diagnostics.stop_reason = "已完成两次复查".into();
        let mut winner = None;
        for attempt in 1..=MAX_RECHECKS {
            if Instant::now() >= deadline {
                diagnostics.stop_reason = "已达到复查时限".into();
                break;
            }
            info.quality_rechecks = attempt;
            let mut trace = ApiTrace::new(
                self.logger.as_deref(),
                ticket.is_some(),
                !original.proxy.is_empty(),
            );
            trace.session_source = "复用新缓存";
            let mut candidate = None;
            let request = async {
                let session = match current.take().filter(|s| !Arc::ptr_eq(s, original)) {
                    Some(session) => session,
                    None => {
                        trace.session_source = "重新获取";
                        Arc::new(ClientSession {
                            proxy: original.proxy.clone(),
                            client: original.client.clone(),
                            ttwid: get_ttwid(&original.client, session_url, &mut trace).await?,
                            created_at: std::time::Instant::now(),
                            created_local: chrono::Local::now(),
                        })
                    }
                };
                let result = request_room(
                    &session,
                    &info.room_id,
                    "ORIGIN",
                    info.video_codec,
                    true,
                    room_api_url,
                    &mut trace,
                )
                .await;
                candidate = Some(session);
                result
            };
            let result = bounded(ticket.as_deref_mut(), async {
                timeout_at(deadline, request)
                    .await
                    .unwrap_or_else(|_| Err(ParseError::new("原画复查超时")))
            })
            .await;
            let round = trace.finish(
                self.logger.as_deref(),
                &info.room_id,
                source,
                prior_attempts + attempt,
                Some(attempt),
                ticket.as_deref(),
                &result,
            );
            diagnostics.rounds.push(round);
            let round = diagnostics.rounds.last_mut().expect("round just added");
            if ticket.as_deref().is_some_and(|t| !t.usable()) {
                return result.map(|_| ());
            }
            let next = match result {
                Ok(next) => next,
                Err(error) => {
                    if error.is_rate_limited() || error.is_authentication_failed() {
                        *cooldown = Some(Instant::now() + LIMIT_COOLDOWN);
                        diagnostics.stop_reason = "接口限流或鉴权失败，暂停复查".into();
                    } else if Instant::now() >= deadline {
                        diagnostics.stop_reason = "复查超时，保留已有结果".into();
                    } else {
                        diagnostics.stop_reason = "复查失败，保留已有结果".into();
                    }
                    break;
                }
            };
            if !next.is_live || next.broadcast_id != info.broadcast_id {
                if next.is_live {
                    round.outcome = "场次变化".into();
                }
                diagnostics.stop_reason = "直播已结束或场次变化，停止复查".into();
                break;
            }
            if !next.stream_url.is_empty()
                && next
                    .stream_quality
                    .better_than(info.stream_quality, info.video_codec)
            {
                diagnostics.selected_round = attempt + 1;
                let reason = next
                    .stream_quality
                    .comparison_reason(info.stream_quality, info.video_codec);
                round.outcome = format!("优于此前结果，{reason}");
                if round.reason == reason || round.reason == "选择可用流" {
                    round.reason.clear();
                }
                info.stream_url = next.stream_url;
                info.stream_quality = next
                    .stream_quality
                    .with_source_and_offers_from(info.stream_quality);
                winner = candidate;
                if info.stream_quality.reached_source() {
                    diagnostics.stop_reason = "已达到主播推流分辨率".into();
                    break;
                }
            } else {
                // A losing reply can still contain the best offer for the other codec.
                if !next.stream_url.is_empty() {
                    round.outcome = "未优于此前结果".into();
                }
                info.stream_quality.include_offers_from(next.stream_quality);
            }
        }
        if let (Some(session), Ok(mut cached)) = (winner, self.session.try_lock()) {
            if cached.as_ref().is_some_and(|s| Arc::ptr_eq(s, original)) {
                *cached = Some(session);
                diagnostics.cache_updated = true;
            }
        }
        Ok(())
    }
}
