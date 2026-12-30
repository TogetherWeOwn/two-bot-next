use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use two_bot_core::analytics_family::{category_of_event, toggle_column};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::{
    format_iso_millis, idempotency_key, parse_iso_millis, place_message, EventType, FunnelEvent,
    MessageLadder, Snowflake, MESSAGE_RUNGS,
};

use super::two_bots::{only_messages, Turn};
use super::{
    decode_error, insert_event, mark_gateway_started, milestone_event, GatewaySessionStore, Held,
    Row,
};
use crate::db::{move_milestone_earlier, FunnelWrite};

pub(super) fn is_message_milestone(event: &FunnelEvent) -> bool {
    MESSAGE_RUNGS.contains(&event.event_type)
}

/// One member's message milestones: the stored rows, what they become, and the
/// messages that change them.
#[derive(Default)]
struct StoredLadder {
    rows: [Option<(i64, String)>; MESSAGE_RUNGS.len()],
    /// Somebody else holds one of these rows, such as the message backfill.
    held: bool,
    rungs: MessageLadder,
    sent: Vec<FunnelEvent>,
}

/// A commit has five seconds, and may move the milestones of four members.
const SHORT_WAIT: &str = "SET LOCAL lock_timeout = '500ms'";

/// Point one member's milestones at earlier messages: all of them or none. The
/// inner error says why they did not move. The outer one means that the
/// transaction itself is lost.
async fn move_milestones(
    tx: &mut Transaction<'_, Postgres>,
    moves: &[(i64, FunnelWrite)],
) -> Result<Result<(), sqlx::Error>, sqlx::Error> {
    let mut attempt = tx.begin().await?;
    let moved = async {
        // The caller can have a limit for the rest of its transaction.
        let before: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
            .fetch_one(&mut *attempt)
            .await?;
        sqlx::query(SHORT_WAIT).execute(&mut *attempt).await?;
        for (id, write) in moves {
            move_milestone_earlier(&mut attempt, *id, write).await?;
        }
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(before)
            .execute(&mut *attempt)
            .await
    }
    .await;
    match moved {
        Ok(_) => attempt.commit().await.map(Ok),
        Err(error) => attempt.rollback().await.map(|()| Err(error)),
    }
}

pub struct FunnelDispatch {
    pub session: GatewaySession,
    pub batch: FunnelBatch,
}

impl FunnelDispatch {
    pub const MAX_GROUP_SIZE: usize = 4;

    pub fn compatible(batch: &FunnelBatch) -> bool {
        batch.bots.is_empty() && batch.snapshots.is_empty() && batch.invite_snapshots.is_empty()
    }

    /// The events and touches of `writes`, as the database function reads them.
    fn request(writes: &[Self]) -> Value {
        let mut events = Vec::new();
        let mut touches = Vec::new();
        for write in writes {
            let sequence = write.session.sequence;
            events.extend(write.batch.events.iter().map(|event| {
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
                    "idempotency_key": idempotency_key(event), "kind": kind,
                    "member_id": event.member_id.map(|id| id.to_string()),
                    "occurred_at": event.occurred_at, "source": event.source,
                    "metadata": metadata, "inviter_id": inviter, "scrubbed_metadata": scrubbed,
                })
            }));
            touches.extend(write.batch.activity.iter().map(|touch| {
                json!({
                    "sequence": sequence, "guild_id": touch.guild_id.to_string(),
                    "family": toggle_column(touch.family), "member_id": touch.member_id.to_string(),
                    "occurred_at": touch.at,
                })
            }));
        }
        json!({"events": events, "touches": touches})
    }
}

#[derive(Deserialize)]
struct CheckpointReply {
    previous_sequence: Option<u64>,
    failures: Vec<(i64, String)>,
    created: bool,
}

impl CheckpointReply {
    fn warn_of_failures(&self) {
        for (row_identity, error_code) in &self.failures {
            tracing::warn!(
                target: "two_bot_cutover::gateway_session",
                table = "events",
                row_identity,
                error_code,
                "rollback_journal record failed; primary gateway batch write kept",
            );
        }
    }
}

impl GatewaySessionStore {
    /// Keep a member's first three messages in the order they were sent.
    ///
    /// During a deploy two processes share a member's messages. They can commit
    /// them in any order, and each knows only its own. So merge new messages
    /// into the stored milestones: a row moves to an earlier message that
    /// arrived late, never to a later one, as in the message backfill. The
    /// batches keep only the milestones that need a new row.
    ///
    /// A move that fails does not fail the commit, and neither do milestones that
    /// somebody else holds. The member's rows stay as they are, and the messages wait
    /// for [`Self::settle_late_messages`].
    ///
    /// Call with the shard's checkpoint lock held, so that nobody else commits
    /// a milestone between the read and the insert.
    pub(super) async fn settle_message_milestones(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        batches: impl IntoIterator<Item = &mut FunnelBatch>,
    ) -> Result<(), sqlx::Error> {
        let guild = self.guild_id.parse().map_err(decode_error)?;
        let mut sent = Vec::new();
        let mut last = None;
        for batch in batches {
            sent.extend(batch.events.extract_if(.., |event| {
                is_message_milestone(event) && event.guild_id == guild
            }));
            last = Some(batch);
        }
        let Some(batch) = last.filter(|_| !sent.is_empty()) else {
            return Ok(());
        };
        let keys: Vec<String> = sent
            .iter()
            .flat_map(|event| {
                MESSAGE_RUNGS.map(|event_type| {
                    idempotency_key(&FunnelEvent {
                        event_type,
                        ..event.clone()
                    })
                })
            })
            .collect();
        // Leave the rows of a guild that turned activity off alone, and those
        // of a member who opted out. The insert below skips such messages. A row
        // that somebody else holds comes as it was, without waiting for it.
        type Stored = (
            i64,
            String,
            String,
            OffsetDateTime,
            String,
            Option<String>,
            bool,
        );
        let rows: Vec<Stored> = sqlx::query_as(
            "WITH free AS MATERIALIZED (
                 SELECT * FROM events WHERE idempotency_key = ANY($1) FOR UPDATE SKIP LOCKED
             ), stored AS (
                 SELECT *, FALSE AS held FROM free
                 UNION ALL
                 SELECT *, TRUE FROM events
                 WHERE idempotency_key = ANY($1) AND id NOT IN (SELECT id FROM free)
             )
             SELECT id, event_type, member_id, occurred_at, source, metadata, held FROM stored
             WHERE NOT EXISTS (SELECT FROM privacy_opt_outs AS choice
                     WHERE choice.guild_id = $2 AND choice.member_id = stored.member_id)
                 AND NOT EXISTS (SELECT FROM guild_analytics_settings AS settings
                     WHERE settings.guild_id = $2 AND NOT settings.activity_enabled)",
        )
        .bind(&keys)
        .bind(&self.guild_id)
        .fetch_all(&mut **tx)
        .await?;
        let mut ladders: BTreeMap<Option<Snowflake>, StoredLadder> = BTreeMap::new();
        for (id, kind, member, at, source, metadata, held) in rows {
            let event = milestone_event(guild, (kind, member, at, source, metadata))?;
            let Some(rung) = MESSAGE_RUNGS
                .iter()
                .position(|rung| *rung == event.event_type)
            else {
                continue;
            };
            let ladder = ladders.entry(event.member_id).or_default();
            ladder.held |= held;
            ladder.rows[rung] = Some((id, event.occurred_at.clone()));
            ladder.rungs[rung] = Some(event);
        }
        for event in sent {
            let ladder = ladders.entry(event.member_id).or_default();
            // Whoever holds a row may be giving it to an earlier message. Then the one that
            // it has here is stored nowhere, and has to wait like a new one.
            let may_go = ladder.held
                && (ladder.rows.iter().flatten())
                    .any(|(_, stored_at)| *stored_at == event.occurred_at);
            if place_message(&mut ladder.rungs, event.clone()) || may_go {
                ladder.sent.push(event);
            }
        }
        for ladder in ladders.into_values() {
            if ladder.sent.is_empty() {
                continue;
            }
            let any_row = ladder.rows.iter().flatten().map(|(id, _)| *id).next();
            let mut new = Vec::new();
            let mut moves = Vec::new();
            for (row, event) in ladder.rows.into_iter().zip(ladder.rungs) {
                match (row, event) {
                    (None, Some(event)) => new.push(event),
                    (Some((id, stored_at)), Some(event)) if event.occurred_at != stored_at => {
                        moves.push((id, self.funnel_write(event)));
                    }
                    _ => {}
                }
            }
            let failed = if ladder.held {
                any_row.map(|row| (row, None))
            } else if let Some(&(row, _)) = moves.first() {
                let moved = move_milestones(tx, &moves).await?;
                moved.err().map(|error| (row, Some(error)))
            } else {
                None
            };
            let Some((row, error)) = failed else {
                batch.events.extend(new);
                continue;
            };
            tracing::warn!(
                target: "two_bot_cutover::gateway_session",
                row_identity = row,
                held = ladder.held,
                error_code = error
                    .as_ref()
                    .and_then(|error| error.as_database_error()?.code())
                    .as_deref(),
                "late message waits; its milestones could not move",
            );
            self.keep_waiting(tx, row, &ladder.sent).await?;
        }
        Ok(())
    }

    /// Note messages for [`Self::settle_late_messages`], in the transaction that
    /// saves the position after them. The note has the id of one of the member's
    /// milestones, the time and the channel. Without the note, nothing is saved.
    async fn keep_waiting(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        row: i64,
        messages: &[FunnelEvent],
    ) -> Result<(), sqlx::Error> {
        for message in messages {
            let at = parse_iso_millis(&message.occurred_at)
                .ok_or_else(|| sqlx::Error::InvalidArgument("message time".into()))?;
            sqlx::query(
                "INSERT INTO backfill_cursors (family, cursor) VALUES ($1, $2)
                 ON CONFLICT (family) DO NOTHING",
            )
            .bind(format!("{}{row}:{at}", self.note_prefix()))
            .bind(&message.source)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    fn note_prefix(&self) -> String {
        format!("late-message:{}:", self.guild_id)
    }

    /// Retry the messages whose milestones could not move, the one tried longest
    /// ago first, until one fails again. Returns how many still wait.
    pub async fn settle_late_messages(&self) -> Result<i64, sqlx::Error> {
        // The note of a removed member must not wait behind one that fails.
        sqlx::query(
            "DELETE FROM backfill_cursors WHERE starts_with(family, $1) AND NOT EXISTS (
                 SELECT FROM events WHERE id = split_part(family, ':', 3)::bigint)",
        )
        .bind(self.note_prefix())
        .execute(&self.pool)
        .await?;
        let mut waiting = i64::MAX;
        loop {
            let _turn = self.writer.lock().await;
            let left: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM backfill_cursors WHERE starts_with(family, $1)",
            )
            .bind(self.note_prefix())
            .fetch_one(&self.pool)
            .await?;
            if left == 0 || left >= waiting {
                return Ok(left);
            }
            waiting = left;
            self.settle_late_message().await?;
        }
    }

    async fn settle_late_message(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        // Commits wait for this one, so it must not wait long itself.
        sqlx::query(SHORT_WAIT).execute(&mut *tx).await?;
        self.lock_funnel_checkpoint(&mut tx, false).await?;
        let note: Option<(String, String)> = sqlx::query_as(
            "DELETE FROM backfill_cursors WHERE family = (
                 SELECT family FROM backfill_cursors WHERE starts_with(family, $1)
                 ORDER BY updated_at, family LIMIT 1)
             RETURNING family, cursor",
        )
        .bind(self.note_prefix())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((family, source)) = note else {
            return Ok(());
        };
        let (row, at) = family
            .strip_prefix(&self.note_prefix())
            .and_then(|note| note.split_once(':'))
            .ok_or_else(|| sqlx::Error::InvalidArgument("late message note".into()))?;
        // Without a row, the member was erased or opted out since. A guild that
        // turned activity off since does not want the message either.
        let member: Option<String> = sqlx::query_scalar(
            "SELECT member_id FROM events
             WHERE id = $1 AND guild_id = $2
               AND NOT EXISTS (SELECT FROM privacy_opt_outs AS choice
                   WHERE choice.guild_id = $2 AND choice.member_id = events.member_id)
               AND NOT EXISTS (SELECT FROM guild_analytics_settings AS settings
                   WHERE settings.guild_id = $2 AND NOT settings.activity_enabled)",
        )
        .bind(row.parse::<i64>().map_err(decode_error)?)
        .bind(&self.guild_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(member) = member {
            let mut batch = FunnelBatch::default();
            batch.events.push(FunnelEvent {
                guild_id: self.guild_id.parse().map_err(decode_error)?,
                member_id: Some(member.parse().map_err(decode_error)?),
                event_type: EventType::FirstMessage,
                occurred_at: format_iso_millis(at.parse().map_err(decode_error)?),
                source,
                metadata: None,
                dedupe_token: None,
            });
            self.settle_message_milestones(&mut tx, [&mut batch])
                .await?;
            for event in batch.events {
                insert_event(&mut tx, &event, &self.funnel_write(event.clone())).await?;
            }
        }
        tx.commit().await
    }

    fn funnel_write(&self, event: FunnelEvent) -> FunnelWrite {
        FunnelWrite {
            member_id: event.member_id.map(|id| id.to_string()),
            guild_id: self.guild_id.clone(),
            event_type: event.event_type.as_str().to_owned(),
            occurred_at: event.occurred_at,
            source: event.source,
            metadata: event.metadata.map(|metadata| metadata.to_string()),
        }
    }

    /// Every checkpoint writer takes the table locks first and then the shard
    /// lock, as the checkpoint triggers do.
    pub(super) async fn lock_funnel_checkpoint(
        &self,
        tx: &mut PgConnection,
        writes_event_store: bool,
    ) -> Result<(), sqlx::Error> {
        let tables = if writes_event_store {
            "LOCK TABLE event_store, events, invite_snapshots, members, privacy_opt_outs IN ROW EXCLUSIVE MODE"
        } else {
            "LOCK TABLE events, invite_snapshots, members, privacy_opt_outs IN ROW EXCLUSIVE MODE"
        };
        sqlx::query(tables).execute(&mut *tx).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("gateway:{}:{}", self.guild_id, self.shard_id))
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    /// Atomically apply up to four consecutive funnel dispatches with a
    /// shared checkpoint. Receipts are available only after commit.
    pub async fn commit_funnel_group(
        &self,
        mut writes: Vec<FunnelDispatch>,
    ) -> Result<Vec<DispatchAction>, sqlx::Error> {
        let mut row = self.writer.lock().await;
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
        let next = |row: &Row, place| {
            let trust = row.trust_in(&cursor.session_id);
            Held::saved(place, &cursor.session_id, sequence, trust)
        };
        let receipts = |reply: &CheckpointReply| {
            let applied = |sequence| {
                let previous = reply.previous_sequence;
                if previous.is_some_and(|previous| previous >= sequence) {
                    DispatchAction::Duplicate
                } else {
                    DispatchAction::Apply
                }
            };
            sequences.iter().copied().map(applied).collect()
        };

        // Only a dispatch with a milestone, and a save while another bot may run, take
        // the extra round trips further down.
        let alone = row.held().is_none_or(|held| held.place == self.shard_id)
            && !row.begins(&cursor.session_id, self.shard_id);
        if alone
            && !writes
                .iter()
                .any(|write| write.batch.events.iter().any(is_message_milestone))
        {
            // Keep COMMIT as a separate client decision. A writer killed while
            // the checkpoint is still blocked must leave the transaction open
            // for PostgreSQL to roll back on disconnect.
            let mut tx = self.pool.begin().await?;
            self.hold(&mut row, &mut tx).await?;
            let next = next(&row, self.shard_id);
            let request = FunnelDispatch::request(&writes);
            let reply = self
                .write_group(&mut tx, &row, &next, &cursor, request)
                .await?;
            match (reply, row.held()) {
                (Some(reply), held) if held.is_none() || !reply.created => {
                    tx.commit().await?;
                    *row = Row::Held(next);
                    reply.warn_of_failures();
                    return Ok(receipts(&reply));
                }
                (None, held) => {
                    let found = self.checkpoint(self.shard_id, &mut tx).await?;
                    tx.rollback().await?;
                    let stored = found.map(|(_, _, stored)| stored);
                    if held.is_none_or(|held| stored.as_ref() == Some(&held.stored)) {
                        return Ok(vec![DispatchAction::Duplicate; sequences.len()]);
                    }
                }
                (Some(_), _) => tx.rollback().await?,
            }
            // The row is not as this process left it. A newer bot may have moved it.
        }

        let mut tx = self.pool.begin().await?;
        self.lock_funnel_checkpoint(&mut tx, false).await?;
        let turn = self.place_for(&mut row, &mut tx, &cursor).await?;
        let place = turn.place(self.shard_id);
        if turn != Turn::Newest {
            for write in &mut writes {
                only_messages(&mut write.batch);
            }
        }
        let applied: Option<i64> = sqlx::query_scalar(
            "SELECT seq FROM gateway_sessions
             WHERE guild_id = $1 AND shard_id = $2 AND session_id = $3",
        )
        .bind(&self.guild_id)
        .bind(place)
        .bind(&cursor.session_id)
        .fetch_optional(&mut *tx)
        .await?;
        // The checkpoint skips dispatches it already applied, so those
        // must not take a milestone here.
        let fresh = writes.iter_mut().filter(|write| {
            applied.is_none_or(|applied| {
                i64::try_from(write.session.sequence).is_ok_and(|sequence| sequence > applied)
            })
        });
        self.settle_message_milestones(&mut tx, fresh.map(|write| &mut write.batch))
            .await?;
        let next = next(&row, place);
        let request = FunnelDispatch::request(&writes);
        let reply = self
            .write_group(&mut tx, &row, &next, &cursor, request)
            .await?;
        let Some(reply) = reply else {
            tx.rollback().await?;
            return Ok(vec![DispatchAction::Duplicate; sequences.len()]);
        };
        tx.commit().await?;
        *row = Row::Held(next);
        reply.warn_of_failures();
        Ok(receipts(&reply))
    }

    /// Save a group in the row of `next`, if that is still as in `row`.
    async fn write_group(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        row: &Row,
        next: &Held,
        cursor: &GatewaySession,
        request: Value,
    ) -> Result<Option<CheckpointReply>, sqlx::Error> {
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
        .bind(next.place)
        .bind(&cursor.session_id)
        .bind(i64::try_from(cursor.sequence).map_err(decode_error)?)
        .bind(self.resume_policy.normalize(&cursor.resume_url))
        .bind(cursor.updated_at_ms)
        .bind(sqlx::types::Json(request))
        .bind(&next.stored)
        .bind(row.stored())
        .fetch_optional(&mut **tx)
        .await?;
        if reply.is_some() {
            mark_gateway_started(tx).await?;
        }
        Ok(reply.map(|sqlx::types::Json(reply)| reply))
    }
}
