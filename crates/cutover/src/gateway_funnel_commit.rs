use serde::Deserialize;
use serde_json::{json, Value};
use two_bot_core::analytics_family::{category_of_event, toggle_column};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::{idempotency_key, EventType};

use super::{record_changed, voice_visits, GatewaySessionStore, Held};

pub struct FunnelDispatch {
    pub session: GatewaySession,
    pub batch: FunnelBatch,
}

impl FunnelDispatch {
    pub const MAX_GROUP_SIZE: usize = 4;

    pub fn compatible(batch: &FunnelBatch) -> bool {
        batch.bots.is_empty() && batch.snapshots.is_empty() && batch.invite_snapshots.is_empty()
    }

    fn append(self, events: &mut Vec<Value>, touches: &mut Vec<Value>) {
        let sequence = self.session.sequence;
        events.extend(self.batch.events.into_iter().map(|event| {
            let kind = event.event_type.as_str();
            let metadata = event.metadata.as_ref().map(Value::to_string);
            let inviter = (event.event_type == EventType::MemberJoin)
                .then(|| inviter_in_metadata(metadata.as_deref()))
                .flatten();
            let scrubbed = inviter
                .as_deref()
                .and_then(|id| scrubbed_member_join_metadata(metadata.as_deref(), id));
            json!({
                "sequence": sequence, "guild_id": event.guild_id.to_string(),
                "family": category_of_event(kind).map(toggle_column),
                "idempotency_key": idempotency_key(&event), "kind": kind,
                "member_id": event.member_id.map(|id| id.to_string()),
                "occurred_at": event.occurred_at, "source": event.source,
                "metadata": metadata, "inviter_id": inviter, "scrubbed_metadata": scrubbed,
            })
        }));
        touches.extend(self.batch.activity.into_iter().map(|touch| {
            json!({
                "sequence": sequence, "guild_id": touch.guild_id.to_string(),
                "family": toggle_column(touch.family), "member_id": touch.member_id.to_string(),
                "occurred_at": touch.at,
            })
        }));
    }
}

#[derive(Deserialize)]
struct CheckpointReply {
    previous_sequence: Option<u64>,
    failures: Vec<(i64, String)>,
    created: bool,
}

impl GatewaySessionStore {
    /// Atomically apply up to four consecutive funnel dispatches with a
    /// shared checkpoint. Receipts are available only after commit.
    pub async fn commit_funnel_group(
        &self,
        mut writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let mut held = self.writer.lock().await;
        let Some(last) = writes.last() else {
            return Ok(Vec::new());
        };
        if writes.len() > FunnelDispatch::MAX_GROUP_SIZE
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

        // Keep COMMIT as a separate client decision. A writer killed while
        // the checkpoint is still blocked must leave the transaction open
        // for PostgreSQL to roll back on disconnect.
        let mut tx = self.pool.begin().await?;
        self.hold(&mut held, &mut tx).await?;
        let trust = Held::trust_in(held.as_ref(), &cursor.session_id);
        let next = Held::new(&cursor.session_id, sequence, trust);
        let mut batches: Vec<_> = writes
            .iter_mut()
            .map(|write| &mut write.batch.events)
            .collect();
        voice_visits::keep_one_row_per_half(&mut tx, &self.guild_id, &mut batches).await?;
        let mut events = Vec::new();
        let mut touches = Vec::new();
        for write in writes {
            write.append(&mut events, &mut touches);
        }
        let reply = sqlx::query_scalar::<_, sqlx::types::Json<CheckpointReply>>(
            "WITH gateway_funnel_input AS MATERIALIZED (
                SELECT set_config('two_bot.gateway_funnel_request', $7::jsonb::text, true),
                       set_config('two_bot.gateway_funnel_lock_mode', 'inline', true)
             )
             INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at, verified_checkpoint)
             SELECT $1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000), $8 FROM gateway_funnel_input
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                session_id = EXCLUDED.session_id, seq = EXCLUDED.seq,
                resume_url = EXCLUDED.resume_url,
                verified_checkpoint = EXCLUDED.verified_checkpoint,
                updated_at = CASE WHEN gateway_sessions.session_id = EXCLUDED.session_id
                                  THEN GREATEST(gateway_sessions.updated_at, EXCLUDED.updated_at)
                                  ELSE EXCLUDED.updated_at END
             WHERE gateway_sessions.verified_checkpoint IS NOT DISTINCT FROM $9
             RETURNING coalesce(
                CASE WHEN current_setting('two_bot.gateway_funnel_lock_mode', true) = 'locked'
                     THEN nullif(current_setting('two_bot.gateway_funnel_reply', true), '') END,
                'missing gateway funnel lock or receipt'
             )::jsonb || jsonb_build_object('created', gateway_sessions.xmax = 0)",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(&cursor.session_id)
        .bind(sequence)
        .bind(self.resume_policy.normalize(&cursor.resume_url))
        .bind(cursor.updated_at_ms)
        .bind(sqlx::types::Json(json!({"events": events, "touches": touches})))
        .bind(&next.stored)
        .bind(held.as_ref().and_then(|held| held.stored.as_deref()))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(sqlx::types::Json(reply)) = reply else {
            let row = self.checkpoint(&mut tx).await?;
            tx.rollback().await?;
            let stored = row.map(|(_, _, stored)| stored);
            if held
                .as_ref()
                .is_some_and(|held| stored.as_ref() != Some(&held.stored))
            {
                return Err(record_changed());
            }
            return Ok(vec![DispatchAction::Duplicate; sequences.len()]);
        };
        if held.is_some() && reply.created {
            tx.rollback().await?;
            return Err(record_changed());
        }
        tx.commit().await?;
        *held = Some(next);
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
