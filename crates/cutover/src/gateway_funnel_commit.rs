use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{oneshot, MutexGuard};
use two_bot_core::analytics_family::{category_of_event, toggle_column};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::{idempotency_key, EventType};

use super::GatewaySessionStore;

/// Bound the time an ordered writer waits for one compatible successor.
pub const FUNNEL_PAIR_WAIT: Duration = Duration::from_millis(40);

pub struct FunnelDispatch {
    pub session: GatewaySession,
    pub batch: FunnelBatch,
}

impl FunnelDispatch {
    pub fn compatible(batch: &FunnelBatch) -> bool {
        batch.bots.is_empty() && batch.snapshots.is_empty() && batch.invite_snapshots.is_empty()
    }

    pub fn follows(previous: &GatewaySession, next: &GatewaySession) -> bool {
        previous.session_id == next.session_id
            && previous.sequence.checked_add(1) == Some(next.sequence)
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
}

pub(super) struct FunnelOffer {
    session_id: String,
    sequence: u64,
    peer: oneshot::Sender<FunnelPeer>,
}

struct FunnelPeer {
    write: FunnelDispatch,
    reply: oneshot::Sender<DispatchAction>,
}

fn missing_receipt() -> sqlx::Error {
    sqlx::Error::Protocol("gateway checkpoint acknowledgement missing".into())
}

impl GatewaySessionStore {
    pub(super) async fn exclusive_writer(&self) -> MutexGuard<'_, ()> {
        let mut admission = self.funnel_admission.lock().await;
        // A cursor move, clear or independent transaction ends the pair window.
        // Hold admission until we own the writer so later arrivals cannot skip it.
        admission.take();
        self.writer.lock().await
    }

    pub(super) async fn commit_funnel_dispatch(
        &self,
        mut write: FunnelDispatch,
    ) -> Result<DispatchAction, sqlx::Error> {
        i64::try_from(write.session.sequence)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        let mut admission = self.funnel_admission.lock().await;
        if let Some(offer) = admission.take().filter(|offer| {
            offer.session_id == write.session.session_id
                && offer.sequence.checked_add(1) == Some(write.session.sequence)
        }) {
            let (reply, receipt) = oneshot::channel();
            match offer.peer.send(FunnelPeer { write, reply }) {
                Ok(()) => {
                    drop(admission);
                    return receipt.await.map_err(|_| missing_receipt());
                }
                Err(peer) => write = peer.write,
            }
        }

        let _turn = self.writer.lock().await;
        let (peer, mut next) = oneshot::channel();
        *admission = Some(FunnelOffer {
            session_id: write.session.session_id.clone(),
            sequence: write.session.sequence,
            peer,
        });
        drop(admission);

        let peer = match tokio::time::timeout(FUNNEL_PAIR_WAIT, &mut next).await {
            Ok(peer) => peer.ok(),
            Err(_) => {
                next.close();
                next.try_recv().ok()
            }
        };
        let Some(FunnelPeer {
            write: next,
            mut reply,
        }) = peer
        else {
            return self
                .commit_funnel_writes(vec![write])
                .await?
                .pop()
                .ok_or_else(missing_receipt);
        };
        let mut outcomes = tokio::select! {
            biased;
            _ = reply.closed() => return Err(missing_receipt()),
            outcomes = self.commit_funnel_writes(vec![write, next]) => outcomes?,
        };
        let next = outcomes.pop().ok_or_else(missing_receipt)?;
        let first = outcomes.pop().ok_or_else(missing_receipt)?;
        let _ = reply.send(next);
        Ok(first)
    }

    /// Atomically apply one or two consecutive funnel dispatches with a
    /// shared checkpoint. Receipts are available only after commit.
    pub async fn commit_funnel_group(
        &self,
        writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let _turn = self.exclusive_writer().await;
        self.commit_funnel_writes(writes).await
    }

    async fn commit_funnel_writes(
        &self,
        writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let Some(last) = writes.last() else {
            return Ok(Vec::new());
        };
        if writes.len() > 2
            || writes
                .iter()
                .any(|write| !FunnelDispatch::compatible(&write.batch))
            || writes
                .windows(2)
                .any(|pair| !FunnelDispatch::follows(&pair[0].session, &pair[1].session))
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
        let mut events = Vec::new();
        let mut touches = Vec::new();
        for write in writes {
            write.append(&mut events, &mut touches);
        }

        // Keep COMMIT as a separate client decision. A writer killed while
        // the checkpoint is still blocked must leave the transaction open
        // for PostgreSQL to roll back on disconnect.
        let mut tx = self.pool.begin().await?;
        let reply = sqlx::query_scalar::<_, sqlx::types::Json<CheckpointReply>>(
            "WITH gateway_funnel_input AS MATERIALIZED (
                SELECT set_config('two_bot.gateway_funnel_request', $7::jsonb::text, true),
                       set_config('two_bot.gateway_funnel_lock_mode', 'inline', true)
             )
             INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
             SELECT $1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000) FROM gateway_funnel_input
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                session_id = EXCLUDED.session_id, seq = EXCLUDED.seq,
                resume_url = EXCLUDED.resume_url, updated_at = EXCLUDED.updated_at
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
        .bind(sqlx::types::Json(json!({"events": events, "touches": touches})))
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
