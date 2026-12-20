use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use two_bot_core::analytics_family::{category_of_event, toggle_column};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::{idempotency_key, parse_iso_millis, EventType};

use super::GatewaySessionStore;

pub struct FunnelDispatch {
    pub session: GatewaySession,
    pub batch: FunnelBatch,
}

#[derive(Serialize)]
struct WireFunnelEvent {
    sequence: u64,
    guild_id: String,
    family: Option<&'static str>,
    idempotency_key: String,
    kind: &'static str,
    member_id: Option<String>,
    occurred_at: String,
    source: String,
    metadata: Option<String>,
    inviter_id: Option<String>,
    scrubbed_metadata: Option<String>,
}

#[derive(Serialize)]
struct WireActivityTouch {
    sequence: u64,
    guild_id: String,
    family: &'static str,
    member_id: String,
    occurred_at: String,
}

#[derive(Serialize)]
struct WireFunnelPayload {
    events: Vec<WireFunnelEvent>,
    touches: Vec<WireActivityTouch>,
}

impl FunnelDispatch {
    pub const MAX_GROUP_SIZE: usize = 4;
    pub const MAX_BATCH_SIZE: usize = 512;

    pub fn compatible(batch: &FunnelBatch) -> bool {
        batch.bots.is_empty() && batch.snapshots.is_empty() && batch.invite_snapshots.is_empty()
    }

    fn append(
        self,
        events: &mut Vec<WireFunnelEvent>,
        touches: &mut Vec<(Option<i64>, WireActivityTouch)>,
    ) {
        let sequence = self.session.sequence;
        events.extend(self.batch.events.into_iter().map(|event| {
            let kind = event.event_type.as_str();
            let metadata = event.metadata.as_ref().map(serde_json::Value::to_string);
            let inviter = (event.event_type == EventType::MemberJoin)
                .then(|| inviter_in_metadata(metadata.as_deref()))
                .flatten();
            let scrubbed = inviter
                .as_deref()
                .and_then(|id| scrubbed_member_join_metadata(metadata.as_deref(), id));
            let key = idempotency_key(&event);
            WireFunnelEvent {
                sequence,
                guild_id: event.guild_id.to_string(),
                family: category_of_event(kind).map(toggle_column),
                idempotency_key: key,
                kind,
                member_id: event.member_id.map(|id| id.to_string()),
                occurred_at: event.occurred_at,
                source: event.source,
                metadata,
                inviter_id: inviter,
                scrubbed_metadata: scrubbed,
            }
        }));
        touches.extend(self.batch.activity.into_iter().map(|touch| {
            let parsed_ms = parse_iso_millis(&touch.at);
            (
                parsed_ms,
                WireActivityTouch {
                    sequence,
                    guild_id: touch.guild_id.to_string(),
                    family: toggle_column(touch.family),
                    member_id: touch.member_id.to_string(),
                    occurred_at: touch.at,
                },
            )
        }));
    }
}

/// Remove earlier activity touches strictly dominated by a later touch in the
/// same batch for the same `(guild_id, member_id, family)` whose timestamp is
/// at least as recent. Because the retained touch has both a higher sequence
/// and a greater-or-equal timestamp, `max(at)` over `sequence > previous_sequence`
/// is identical for every possible replay watermark.
fn coalesce_touches(touches: Vec<(Option<i64>, WireActivityTouch)>) -> Vec<WireActivityTouch> {
    if touches.len() <= 1 {
        return touches.into_iter().map(|(_, touch)| touch).collect();
    }
    let mut keep = vec![true; touches.len()];
    let mut best_ms: HashMap<(&str, &str, &'static str), i64> = HashMap::new();
    for (idx, (ms, touch)) in touches.iter().enumerate().rev() {
        let Some(ts) = *ms else {
            continue;
        };
        let key = (
            touch.guild_id.as_str(),
            touch.member_id.as_str(),
            touch.family,
        );
        match best_ms.get_mut(&key) {
            Some(later_max) if *later_max >= ts => {
                keep[idx] = false;
            }
            Some(later_max) => {
                *later_max = ts;
            }
            None => {
                best_ms.insert(key, ts);
            }
        }
    }
    touches
        .into_iter()
        .zip(keep)
        .filter_map(|((_, touch), kept)| kept.then_some(touch))
        .collect()
}

#[derive(Deserialize)]
struct CheckpointReply {
    previous_sequence: Option<u64>,
    failures: Vec<(i64, String)>,
}

impl GatewaySessionStore {
    /// Atomically apply up to four consecutive funnel dispatches with a
    /// shared checkpoint. Receipts are available only after commit.
    pub async fn commit_funnel_group(
        &self,
        writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        self.commit_funnel_writes(writes, FunnelDispatch::MAX_GROUP_SIZE)
            .await
    }

    /// Atomically apply a bounded batch of consecutive funnel dispatches with
    /// one shared checkpoint transaction. Preserves identical guild, privacy,
    /// idempotency, rollback-journal, and replay-watermark semantics.
    pub async fn commit_funnel_batch(
        &self,
        writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        self.commit_funnel_writes(writes, FunnelDispatch::MAX_BATCH_SIZE)
            .await
    }

    async fn commit_funnel_writes(
        &self,
        writes: Vec<FunnelDispatch>,
        max_len: usize,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let _turn = self.writer.lock().await;
        let Some(last) = writes.last() else {
            return Ok(Vec::new());
        };
        if writes.len() > max_len
            || writes
                .iter()
                .any(|write| !FunnelDispatch::compatible(&write.batch))
            || writes.windows(2).any(|pair| {
                pair[0].session.session_id != pair[1].session.session_id
                    || pair[0].session.sequence.checked_add(1) != Some(pair[1].session.sequence)
            })
        {
            return Err(sqlx::Error::InvalidArgument(
                "invalid gateway funnel group".into(),
            ));
        }
        let cursor = last.session.clone();
        let sequence =
            i64::try_from(cursor.sequence).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let sequences = writes
            .iter()
            .map(|write| write.session.sequence)
            .collect::<Vec<_>>();
        let mut events = Vec::with_capacity(writes.len());
        let mut raw_touches = Vec::with_capacity(writes.len());
        for write in writes {
            write.append(&mut events, &mut raw_touches);
        }
        let touches = coalesce_touches(raw_touches);
        let payload_json = serde_json::to_string(&WireFunnelPayload { events, touches })
            .map_err(|e| sqlx::Error::Encode(Box::new(e)))?;

        // Keep COMMIT as a separate client decision. A writer killed while
        // the checkpoint is still blocked must leave the transaction open
        // for PostgreSQL to roll back on disconnect.
        let mut tx = self.pool.begin().await?;
        let reply = sqlx::query_scalar::<_, sqlx::types::Json<CheckpointReply>>(
            "WITH gateway_funnel_input AS MATERIALIZED (
                SELECT set_config('two_bot.gateway_funnel_request', $7, true),
                       set_config('two_bot.gateway_funnel_lock_mode', 'inline', true)
             )
             INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
             SELECT $1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000) FROM gateway_funnel_input
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                session_id = EXCLUDED.session_id, seq = EXCLUDED.seq,
                resume_url = EXCLUDED.resume_url,
                updated_at = CASE WHEN gateway_sessions.session_id = EXCLUDED.session_id
                                  THEN GREATEST(gateway_sessions.updated_at, EXCLUDED.updated_at)
                                  ELSE EXCLUDED.updated_at END
             RETURNING coalesce(
                CASE WHEN current_setting('two_bot.gateway_funnel_lock_mode', true) = 'locked'
                     THEN nullif(current_setting('two_bot.gateway_funnel_reply', true), '') END,
                'missing gateway funnel lock or receipt'
             )::jsonb",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(&cursor.session_id)
        .bind(sequence)
        .bind(self.resume_policy.normalize(&cursor.resume_url))
        .bind(cursor.updated_at_ms)
        .bind(payload_json)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(sqlx::types::Json(reply)) = reply else {
            tx.rollback().await?;
            return Ok(vec![DispatchAction::Duplicate; sequences.len()]);
        };
        tx.commit().await?;
        for (row_identity, error_code) in reply.failures {
            tracing::warn!(
                target: "two_bot_cutover::gateway_session",
                table = "events",
                row_identity,
                error_code,
                "rollback_journal record failed; primary gateway batch write kept",
            );
        }
        Ok(sequences
            .into_iter()
            .map(|sequence| {
                if reply
                    .previous_sequence
                    .is_some_and(|prior| prior >= sequence)
                {
                    DispatchAction::Duplicate
                } else {
                    DispatchAction::Apply
                }
            })
            .collect())
    }
}
