//! Which of two running bots saves a dispatch that is not a message.
//!
//! When Discord refuses to resume a session, the new bot begins one of its own, and the
//! bot before it can still run. Until the new one gets the list of who is in the server,
//! Discord tells only the older one who joins and leaves the server or a voice room. So the
//! older one goes on saving that until the newest one has saved its list.
//!
//! Discord makes the list at one moment, and the older bot learns of it later. In between,
//! both get the same join or leave. The first one to save it has it, with its job, and the
//! other one finds it here. Every save holds the lock of the shard, so it sees all that is
//! stored before.

use sqlx::{PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{GatewaySession, SESSION_MAX_AGE_MS};
use two_bot_core::{parse_iso_millis, EventType, FunnelEvent};

use super::funnel_commit::is_message_milestone;
use super::{voice_visits, GatewaySessionStore, OLDER};

/// How far apart two running bots can stamp one dispatch.
const RECEIPT_SKEW_MS: i64 = 5_000;

/// Discord has sent join times 400 ms apart for one join.
const JOIN_SKEW_MS: i64 = 1_000;

/// In the metadata of a leave: when the stay that it ended began.
const STAY_BEGAN: &str = "stayBeganMs";

/// The bot that saves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Turn {
    Newest,
    Older {
        /// The `shard_id` of its row.
        place: i32,
        /// When the newest bot got its first list of the server.
        has_list_since_ms: Option<i64>,
    },
}

impl Turn {
    pub(super) fn place(self, shard_id: i32) -> i32 {
        match self {
            Self::Newest => shard_id,
            Self::Older { place, .. } => place,
        }
    }

    /// Drop what the newest bot saves of a dispatch without a join or leave.
    pub(super) fn keep_own(self, received_ms: i64, batch: &mut FunnelBatch) {
        match self {
            Self::Newest => {}
            Self::Older { .. } if self.saves_members(received_ms) => only_messages_and_voice(batch),
            Self::Older { .. } => only_messages(batch),
        }
    }

    /// Whether this bot saves joins, leaves and voice that it got at `received_ms`. An older one
    /// can get one from before the list a little later.
    fn saves_members(self, received_ms: i64) -> bool {
        match self {
            Self::Newest => true,
            Self::Older {
                has_list_since_ms, ..
            } => has_list_since_ms.is_none_or(|list_ms| received_ms <= list_ms + RECEIPT_SKEW_MS),
        }
    }
}

/// What this bot saves of a dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Share {
    /// Everything, with its job.
    Whole,
    /// Save this leave and its job. The stay comparison already ruled out
    /// a repeat, even if a later leave has set the member's left_at.
    DistinctLeave,
    /// What is left in the batch. Another bot saves or has saved the rest.
    Rest,
}

/// The record of a member before an older bot changes it.
#[derive(sqlx::FromRow)]
pub(super) struct KnownMembership {
    member_id: String,
    joined_at: Option<OffsetDateTime>,
    join_source: Option<String>,
    left_at: Option<OffsetDateTime>,
    stay_proven: Option<bool>,
    inactive_flagged_at: Option<OffsetDateTime>,
    pub(super) joined_later: bool,
    left_later: bool,
}

pub(super) fn is_membership(event: &FunnelEvent) -> bool {
    matches!(
        event.event_type,
        EventType::MemberJoin | EventType::MemberLeave
    )
}

/// The short way to save has no place for what this module needs.
pub(super) fn is_shared(batch: &FunnelBatch) -> bool {
    batch.is_server_list || batch.events.iter().any(is_membership)
}

/// What an older bot always saves, because Discord can have sent a message to it alone.
pub(super) fn only_messages(batch: &mut FunnelBatch) {
    batch.events.retain(is_message_milestone);
    batch.bots.clear();
    batch.discord_join = None;
    without_lists(batch);
}

/// The same in time for the list, with voice.
fn only_messages_and_voice(batch: &mut FunnelBatch) {
    let voice: Vec<_> = (batch.events)
        .extract_if(.., |event| voice_visits::is_voice(event))
        .collect();
    only_messages(batch);
    batch.events.extend(voice);
}

const OLDER_LEAVE: &str = "olderBotLeave";
const BOTH_SAW_LEAVE: &str = "bothSawLeave";
const OTHER_STAY_BEGAN: &str = "otherStayBeganMs";

fn leave_marker(key: &str) -> String {
    format!(r#""{key}":true"#)
}

fn stay_pattern(key: &str) -> String {
    format!("\"{key}\":([0-9]+)")
}

fn without_lists(batch: &mut FunnelBatch) {
    batch.snapshots.clear();
    batch.invite_snapshots.clear();
    batch.is_server_list = false;
}

impl GatewaySessionStore {
    /// Leave in `batch` only what this bot has to save.
    pub(super) async fn share(
        &self,
        tx: &mut PgConnection,
        turn: Turn,
        session: &GatewaySession,
        batch: &mut FunnelBatch,
    ) -> Result<Share, sqlx::Error> {
        let member = batch.events.iter_mut().find(|event| is_membership(event));
        let Some(event) = member.filter(|_| turn.saves_members(session.updated_at_ms)) else {
            if turn == Turn::Newest {
                return Ok(Share::Whole);
            }
            turn.keep_own(session.updated_at_ms, batch);
            return Ok(Share::Rest);
        };
        if turn == Turn::Newest && !self.has_older_bot(tx).await? {
            return Ok(Share::Whole);
        }
        let is_leave = event.event_type == EventType::MemberLeave;
        let older = turn != Turn::Newest;
        if is_leave && (older || batch.left_stay_ms.is_some()) {
            let mut metadata = serde_json::json!({});
            if older {
                metadata[OLDER_LEAVE] = true.into();
            }
            if let Some(began_ms) = batch.left_stay_ms {
                metadata[STAY_BEGAN] = began_ms.into();
            }
            event.metadata = Some(metadata);
        }
        let is_stored = if is_leave {
            self.other_bot_stored_leave(tx, event, batch.left_stay_ms, !older)
                .await?
        } else {
            let has_discord_time = batch.discord_join.is_some();
            self.other_bot_stored_join(tx, event, has_discord_time, older)
                .await?
        };
        if turn != Turn::Newest {
            without_lists(batch);
        }
        if !is_stored {
            return Ok(if is_leave {
                Share::DistinctLeave
            } else {
                Share::Whole
            });
        }
        batch.events.retain(|event| !is_membership(event));
        batch.discord_join = None;
        Ok(Share::Rest)
    }

    async fn has_older_bot(&self, tx: &mut PgConnection) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM gateway_sessions
                 WHERE guild_id = $1 AND shard_id > $2 AND shard_id % $3 = $2
                   AND resume_url <> '')",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .fetch_one(tx)
        .await
    }

    /// Whether another bot stored this join already. It has the time that Discord gave. If
    /// Discord gave none, it has the time at which each bot got it. A known stay
    /// can end before a return even if the leave reaches us after the return.
    /// A receipt between two join timestamps cannot separate them if the
    /// leave ended a stay that began before both observations.
    /// Only a leave this bot saw proves that ordering. The other bot may have
    /// already stored the entire stay before this bot saves its copy of the join.
    /// The join writer may have been second to save the leave. Match either
    /// observed start exactly, so a nearby stay cannot stand in for this one.
    async fn other_bot_stored_join(
        &self,
        tx: &mut PgConnection,
        join: &FunnelEvent,
        has_discord_time: bool,
        older: bool,
    ) -> Result<bool, sqlx::Error> {
        let skew_ms = if has_discord_time {
            JOIN_SKEW_MS
        } else {
            RECEIPT_SKEW_MS
        };
        let matched: Option<(i64, Option<String>, bool)> = sqlx::query_as(
            "WITH candidates AS (
                 SELECT id, metadata, occurred_at,
                        to_timestamp(substring(metadata FROM $9)::double precision / 1000) AS alternate
                 FROM events
                 WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_join'
                   AND occurred_at BETWEEN $3::timestamptz - $4 * interval '1 millisecond'
                                       AND $3::timestamptz + $4 * interval '1 millisecond'
             )
             SELECT id, metadata, occurred_at <> $3::timestamptz FROM candidates AS stored
             WHERE alternate = $3::timestamptz OR NOT EXISTS (
                       SELECT FROM events AS leave
                       WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_leave'
                         AND ((occurred_at > LEAST(stored.occurred_at, $3::timestamptz)
                               AND occurred_at < GREATEST(stored.occurred_at, $3::timestamptz)
                               AND COALESCE(to_timestamp(substring(leave.metadata FROM $5)::double precision / 1000)
                                   >= LEAST(stored.occurred_at, $3::timestamptz), true))
                              OR (stored.occurred_at < $3::timestamptz
                                  AND ((strpos(metadata, $6) > 0) = $7 OR strpos(metadata, $8) > 0)
                                  AND ARRAY[stored.occurred_at, stored.alternate]
                                      && ARRAY[
                                      to_timestamp(substring(leave.metadata FROM $5)::double precision / 1000),
                                      to_timestamp(substring(leave.metadata FROM $9)::double precision / 1000)])))
             ORDER BY (alternate IS NOT DISTINCT FROM $3::timestamptz) DESC,
                      abs(extract(epoch FROM occurred_at - $3::timestamptz)), id DESC LIMIT 1",
        )
        .bind(&self.guild_id)
        .bind(join.member_id.map(|id| id.to_string()))
        .bind(&join.occurred_at)
        .bind(skew_ms as f64)
        .bind(stay_pattern(STAY_BEGAN))
        .bind(leave_marker(OLDER_LEAVE))
        .bind(older)
        .bind(leave_marker(BOTH_SAW_LEAVE))
        .bind(stay_pattern(OTHER_STAY_BEGAN))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, metadata, different)) = matched else {
            return Ok(false);
        };
        // This bot can be first to save the leave and return. Do not wait
        // for the other leave to connect the two observations of this join.
        if has_discord_time && different {
            let Some(start) = parse_iso_millis(&join.occurred_at) else {
                return Ok(true);
            };
            let Ok(mut data) =
                serde_json::from_str::<serde_json::Value>(metadata.as_deref().unwrap_or("{}"))
            else {
                return Ok(true);
            };
            if data.is_object() && data.get(OTHER_STAY_BEGAN).is_none() {
                data[OTHER_STAY_BEGAN] = start.into();
                sqlx::query("UPDATE events SET metadata = $2 WHERE id = $1 AND metadata IS NOT DISTINCT FROM $3")
                    .bind(id)
                    .bind(data.to_string())
                    .bind(metadata)
                    .execute(tx)
                    .await?;
            }
        }
        Ok(true)
    }

    /// Whether another bot stored this leave already.
    ///
    /// It has the time at which each bot got it, and with a quick return these overlap. So
    /// it is the same one if it ended the same stay. If a bot does not know when the stay
    /// began, a leave shortly before or after counts, unless the member joined in between.
    /// Even within the join timestamp tolerance, a recorded return between the two
    /// leaves identifies distinct stays. On resume the older bot may have saved a
    /// leave outside normal receipt skew. Only extend matching for that direction
    /// during the resume window, without a recorded return.
    /// Two short stays may both be within tolerance. Prefer a proven match
    /// on the join's two start times before comparing receipt times.
    async fn other_bot_stored_leave(
        &self,
        tx: &mut PgConnection,
        leave: &FunnelEvent,
        began_ms: Option<i64>,
        newest: bool,
    ) -> Result<bool, sqlx::Error> {
        let matched: Option<(i64, Option<String>)> = sqlx::query_as(
            "WITH stored AS (
                 SELECT id AS leave_id, metadata, occurred_at AS at, $3::timestamptz AS new_at,
                        to_timestamp($4::double precision / 1000) AS new_began,
                        to_timestamp(substring(metadata FROM $5)::double precision / 1000) AS began
                 FROM events
                 WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_leave'
             )
             SELECT leave_id, metadata FROM stored WHERE CASE
                     WHEN began IS NOT NULL AND new_began IS NOT NULL
                     THEN began BETWEEN new_began - $6 * interval '1 millisecond'
                                    AND new_began + $6 * interval '1 millisecond'
                         AND NOT EXISTS (
                             SELECT FROM events
                             WHERE guild_id = $1 AND member_id = $2
                               AND event_type = 'member_join'
                               AND occurred_at > LEAST(began, new_began)
                               AND occurred_at <= GREATEST(began, new_began)
                               AND occurred_at <= GREATEST(at, new_at)
                               AND (occurred_at > LEAST(at, new_at) OR id > leave_id))
                     ELSE (at BETWEEN new_at - $7 * interval '1 millisecond'
                                  AND new_at + $7 * interval '1 millisecond'
                           OR ($8 AND new_began IS NULL AND strpos(metadata, $9) > 0
                               AND at BETWEEN new_at - $10 * interval '1 millisecond' AND new_at
                               AND NOT EXISTS (
                                   SELECT FROM events
                                   WHERE guild_id = $1 AND member_id = $2
                                     AND event_type = 'member_join' AND id > leave_id)))
                         AND at >= COALESCE(new_began, at)
                         AND new_at >= COALESCE(began, new_at)
                         AND NOT EXISTS (
                             SELECT FROM events
                             WHERE guild_id = $1 AND member_id = $2
                               AND event_type = 'member_join'
                               AND occurred_at > LEAST(at, new_at)
                               AND occurred_at < GREATEST(at, new_at))
                 END
             ORDER BY CASE WHEN began = new_began OR EXISTS (
                          SELECT FROM events
                          WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_join'
                            AND occurred_at IN (began, new_began)
                            AND to_timestamp(substring(metadata FROM $11)::double precision / 1000)
                                = CASE WHEN occurred_at = began THEN new_began ELSE began END
                      ) THEN 0 ELSE 1 END,
                      abs(extract(epoch FROM at - new_at)), leave_id DESC LIMIT 1",
        )
        .bind(&self.guild_id)
        .bind(leave.member_id.map(|id| id.to_string()))
        .bind(&leave.occurred_at)
        .bind(began_ms)
        .bind(stay_pattern(STAY_BEGAN))
        .bind(JOIN_SKEW_MS as f64)
        .bind(RECEIPT_SKEW_MS as f64)
        .bind(newest)
        .bind(leave_marker(OLDER_LEAVE))
        .bind(SESSION_MAX_AGE_MS as f64)
        .bind(stay_pattern(OTHER_STAY_BEGAN))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, metadata)) = matched else {
            return Ok(false);
        };
        // Even when the other bot already queued the goodbye, seeing the leave
        // orders this bot's next join. Keep that fact with the original stay
        // under the shard lock, in the same transaction as the checkpoint.
        let Some(raw) = metadata else { return Ok(true) };
        let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(true);
        };
        let saved_by_older = data[OLDER_LEAVE] == true;
        if saved_by_older == newest && data[STAY_BEGAN].is_i64() && data[BOTH_SAW_LEAVE] != true {
            data[BOTH_SAW_LEAVE] = true.into();
            if let Some(other) = began_ms.filter(|ms| Some(*ms) != data[STAY_BEGAN].as_i64()) {
                data[OTHER_STAY_BEGAN] = other.into();
            }
            sqlx::query("UPDATE events SET metadata = $2 WHERE id = $1 AND metadata = $3")
                .bind(id)
                .bind(data.to_string())
                .bind(raw)
                .execute(tx)
                .await?;
        }
        Ok(true)
    }

    fn list_note(&self) -> String {
        format!("gateway-list:{}:{}", self.guild_id, self.shard_id)
    }

    /// Tell an older bot that this one has its list. The first list of a session counts,
    /// because Discord sends this bot every join and leave from then on.
    pub(super) async fn note_list(
        &self,
        tx: &mut PgConnection,
        session: &GatewaySession,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO backfill_cursors AS note (family, cursor)
             SELECT $1, $2::text || ':' || $3::text WHERE EXISTS (
                 SELECT FROM gateway_sessions
                 WHERE guild_id = $4 AND shard_id > $5 AND shard_id % $6 = $5
                   AND resume_url <> '')
             ON CONFLICT (family) DO UPDATE SET cursor = EXCLUDED.cursor, updated_at = now()
             WHERE substr(note.cursor, strpos(note.cursor, ':') + 1) <> $3",
        )
        .bind(self.list_note())
        .bind(session.updated_at_ms.to_string())
        .bind(&session.session_id)
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .execute(tx)
        .await?;
        Ok(())
    }

    /// When this bot got the first list of `session`, if an older one ran then.
    pub(super) async fn first_list_of(
        &self,
        tx: &mut PgConnection,
        session: &GatewaySession,
    ) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT split_part(cursor, ':', 1)::bigint FROM backfill_cursors
             WHERE family = $1 AND substr(cursor, strpos(cursor, ':') + 1) = $2",
        )
        .bind(self.list_note())
        .bind(&session.session_id)
        .fetch_optional(tx)
        .await
    }

    /// When the newest bot got the first list of its session, if it has one. The outer
    /// `None` means that it did not refresh its row since `silent_before_ms`.
    pub(super) async fn newest_has_list_since(
        &self,
        tx: &mut PgConnection,
        silent_before_ms: i64,
    ) -> Result<Option<Option<i64>>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT (SELECT split_part(cursor, ':', 1)::bigint FROM backfill_cursors
                     WHERE family = $4
                       AND substr(cursor, strpos(cursor, ':') + 1) = newest.session_id)
             FROM gateway_sessions AS newest
             WHERE guild_id = $1 AND shard_id = $2
               AND updated_at >= to_timestamp($3::double precision / 1000)",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(silent_before_ms)
        .bind(self.list_note())
        .fetch_optional(tx)
        .await
    }

    /// Read what is on record about the member of `event`, before that is stored. A leave
    /// can have a later time than the return after it. Compare the stay starts directly
    /// for ordering. The tolerance used to match duplicate events could hide a return.
    /// An exact alternate start on the current join still refers to the same stay.
    pub(super) async fn known_membership(
        &self,
        tx: &mut PgConnection,
        event: &FunnelEvent,
        left_stay_ms: Option<i64>,
    ) -> Result<Option<KnownMembership>, sqlx::Error> {
        sqlx::query_as(
            "SELECT member_id, joined_at, join_source, left_at, stay_proven, inactive_flagged_at,
                    COALESCE(joined_at > COALESCE(
                        to_timestamp($4::double precision / 1000),
                        $3::timestamptz), false) AND NOT EXISTS (
                        SELECT FROM events
                        WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_join'
                          AND occurred_at = members.joined_at
                          AND substring(metadata FROM $7)::double precision = $4::double precision) AS joined_later,
                    COALESCE(left_at > $3::timestamptz, false) AND NOT EXISTS (
                        SELECT FROM events
                        WHERE $6 AND guild_id = $1 AND member_id = $2
                          AND event_type = 'member_leave' AND occurred_at = members.left_at
                          AND to_timestamp(substring(metadata FROM $5)::double precision / 1000)
                              < $3::timestamptz) AS left_later
             FROM members WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(&self.guild_id)
        .bind(event.member_id.map(|id| id.to_string()))
        .bind(&event.occurred_at)
        .bind(left_stay_ms)
        .bind(stay_pattern(STAY_BEGAN))
        .bind(event.event_type == EventType::MemberJoin)
        .bind(stay_pattern(OTHER_STAY_BEGAN))
        .fetch_optional(tx)
        .await
    }

    /// An older bot can save a join or leave after the newest one saved a later one. The
    /// event is stored, but the later one says whether the member is here.
    pub(super) async fn keep_later_membership(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        known: &KnownMembership,
    ) -> Result<(), sqlx::Error> {
        if !known.joined_later && !known.left_later {
            return Ok(());
        }
        // Restore proof separately because updating joined_at can unset it. A delayed
        // join for a stay that already ended must not establish proof again.
        sqlx::query(
            "UPDATE members SET left_at = $3,
                 joined_at = CASE WHEN $6 THEN $4 ELSE joined_at END,
                 join_source = CASE WHEN $6 THEN $5 ELSE join_source END,
                 inactive_flagged_at = $7
             WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(&self.guild_id)
        .bind(&known.member_id)
        .bind(known.left_at)
        .bind(known.joined_at)
        .bind(&known.join_source)
        .bind(known.joined_later)
        .bind(known.inactive_flagged_at)
        .execute(&mut **tx)
        .await?;
        sqlx::query("UPDATE members SET stay_proven = $3 WHERE guild_id = $1 AND member_id = $2")
            .bind(&self.guild_id)
            .bind(&known.member_id)
            .bind(known.stay_proven.filter(|_| known.joined_later))
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}
