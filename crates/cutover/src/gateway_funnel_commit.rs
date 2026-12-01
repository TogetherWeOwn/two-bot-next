use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Mutex as AsyncMutex, MutexGuard};
use tokio::time::Instant;
use two_bot_core::analytics_family::{category_of_event, toggle_column};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::{idempotency_key, EventType};

use super::GatewaySessionStore;

pub const CHECKPOINT_GROUP_WINDOW: Duration = Duration::from_millis(42);

type Handoff = (FunnelDispatch, oneshot::Sender<DispatchAction>);

struct Waiting {
    session_id: String,
    sequence: u64,
    expires: Instant,
    sender: oneshot::Sender<Handoff>,
}

#[derive(Default)]
pub(super) struct FunnelWriter {
    waiting: Mutex<Option<Waiting>>,
    turn: AsyncMutex<()>,
}

enum Submission {
    Lead(Box<FunnelDispatch>, Instant, oneshot::Receiver<Handoff>),
    Follow(oneshot::Receiver<DispatchAction>),
}

impl FunnelWriter {
    fn admit(&self, mut write: FunnelDispatch) -> Submission {
        let mut slot = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(waiting) = slot.take().filter(|first| {
            now < first.expires
                && first.session_id == write.session.session_id
                && first.sequence.checked_add(1) == Some(write.session.sequence)
        }) {
            let (reply, receipt) = oneshot::channel();
            match waiting.sender.send((write, reply)) {
                Ok(()) => return Submission::Follow(receipt),
                Err((unclaimed, _)) => write = unclaimed,
            }
        }
        let (sender, receiver) = oneshot::channel();
        let expires = now + CHECKPOINT_GROUP_WINDOW;
        *slot = Some(Waiting {
            session_id: write.session.session_id.clone(),
            sequence: write.session.sequence,
            expires,
            sender,
        });
        Submission::Lead(Box::new(write), expires, receiver)
    }

    pub(super) async fn barrier(&self) -> MutexGuard<'_, ()> {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.turn.lock().await
    }
}

pub(super) fn missing_ack() -> sqlx::Error {
    sqlx::Error::Protocol("gateway checkpoint acknowledgement missing".into())
}

pub struct FunnelDispatch {
    pub session: GatewaySession,
    pub batch: FunnelBatch,
}

impl FunnelDispatch {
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
}

impl GatewaySessionStore {
    /// Submit one prepared dispatch to the shared bounded writer and await its durable receipt.
    pub async fn submit_funnel(
        &self,
        write: FunnelDispatch,
    ) -> Result<DispatchAction, sqlx::Error> {
        let (first, expires, mut pending) = match self.writer.admit(write) {
            Submission::Lead(first, expires, pending) => (first, expires, pending),
            Submission::Follow(receipt) => return receipt.await.map_err(|_| missing_ack()),
        };
        let _turn = self.writer.turn.lock().await;
        let next = match tokio::time::timeout_at(expires, &mut pending).await {
            Ok(result) => result.ok(),
            Err(_) => {
                pending.close();
                pending.try_recv().ok()
            }
        };
        let mut writes = vec![*first];
        let reply = next
            .filter(|(_, reply)| !reply.is_closed())
            .map(|(write, reply)| {
                writes.push(write);
                reply
            });
        // Dropping the writer also drops its transaction and pending receipt.
        let mut receipts = self.commit_funnel_in_turn(writes).await?.into_iter();
        let first = receipts.next().ok_or_else(missing_ack)?;
        if let Some(reply) = reply {
            let _ = reply.send(receipts.next().ok_or_else(missing_ack)?);
        }
        Ok(first)
    }

    /// Atomically apply one or two consecutive funnel dispatches with a
    /// shared checkpoint. Receipts are available only after commit.
    pub async fn commit_funnel_group(
        &self,
        writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let _turn = self.writer.barrier().await;
        self.commit_funnel_in_turn(writes).await
    }

    pub(super) async fn commit_funnel_in_turn(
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
        let mut events = Vec::new();
        let mut touches = Vec::new();
        for write in writes {
            write.append(&mut events, &mut touches);
        }

        let mut tx = self.pool.begin().await?;
        // Keep the opt-out lock order before the trigger takes the shard lock.
        sqlx::query(
            "LOCK TABLE events, invite_snapshots, members, privacy_opt_outs IN ROW EXCLUSIVE MODE",
        )
        .execute(&mut *tx)
        .await?;
        // Exactly one checkpoint row consumes the transaction-local request.
        let reply = sqlx::query_scalar::<_, sqlx::types::Json<CheckpointReply>>(
            "WITH gateway_funnel_input AS MATERIALIZED (
                SELECT set_config('two_bot.gateway_funnel_request', $7::jsonb::text, true)
             )
             INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
             SELECT $1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000) FROM gateway_funnel_input
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                session_id = EXCLUDED.session_id, seq = EXCLUDED.seq,
                resume_url = EXCLUDED.resume_url, updated_at = EXCLUDED.updated_at
             RETURNING nullif(current_setting('two_bot.gateway_funnel_reply', true), '')::jsonb",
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
