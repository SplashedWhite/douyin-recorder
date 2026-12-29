use super::{
    bounded, get_ttwid, recovery_context, request_room, ApiTrace, ClientSession, DouyinParser,
    LiveInfo, ParseError, RequestSource,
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
    pub(super) async fn recheck_origin(
        &self,
        info: &mut LiveInfo,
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
            return Ok(());
        };
        if cooldown.is_some_and(|until| until > Instant::now()) {
            return Ok(());
        }

        // A concurrent start may already have promoted a better session. Test
        // that session first and never overwrite a proxy change or auth refresh.
        let mut current = match self.session.try_lock() {
            Ok(cached) => cached.clone(),
            Err(_) => return Ok(()),
        };
        if current.as_ref().is_none_or(|s| s.proxy != original.proxy) {
            return Ok(());
        }
        let mut winner = None;
        for attempt in 1..=MAX_RECHECKS {
            if Instant::now() >= deadline {
                break;
            }
            info.quality_rechecks = attempt;
            let mut trace = self
                .logger
                .as_ref()
                .is_some_and(|l| l.api_enabled())
                .then(ApiTrace::new);
            let mut candidate = None;
            let request = async {
                let session = match current.take().filter(|s| !Arc::ptr_eq(s, original)) {
                    Some(session) => session,
                    None => Arc::new(ClientSession {
                        proxy: original.proxy.clone(),
                        client: original.client.clone(),
                        ttwid: get_ttwid(&original.client, session_url).await?,
                        created_at: std::time::Instant::now(),
                    }),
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
            if let (Some(logger), Some(trace)) = (&self.logger, trace) {
                let mut record =
                    trace.record(&info.room_id, source, prior_attempts + attempt, &result);
                record["quality_recheck"] = attempt.into();
                logger.write_api(recovery_context(record, ticket.as_deref()));
            }
            if ticket.as_deref().is_some_and(|t| !t.usable()) {
                return result.map(|_| ());
            }
            let next = match result {
                Ok(next) => next,
                Err(error) => {
                    if error.is_rate_limited() || error.is_authentication_failed() {
                        *cooldown = Some(Instant::now() + LIMIT_COOLDOWN);
                    }
                    break;
                }
            };
            if !next.is_live || next.broadcast_id != info.broadcast_id {
                break;
            }
            if !next.stream_url.is_empty()
                && next
                    .stream_quality
                    .better_than(info.stream_quality, info.video_codec)
            {
                info.stream_url = next.stream_url;
                info.stream_quality = next
                    .stream_quality
                    .with_source_and_offers_from(info.stream_quality);
                winner = candidate;
                if info.stream_quality.reached_source() {
                    break;
                }
            } else {
                // A losing reply can still contain the best offer for the other codec.
                info.stream_quality.include_offers_from(next.stream_quality);
            }
        }
        if let (Some(session), Ok(mut cached)) = (winner, self.session.try_lock()) {
            if cached.as_ref().is_some_and(|s| Arc::ptr_eq(s, original)) {
                *cached = Some(session);
            }
        }
        Ok(())
    }
}
