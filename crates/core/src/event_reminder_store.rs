//! Bounded event reminder reads and a durable pre-wire delivery fence.
//!
//! The existing scheduler supplies timing and confirmed channel transport. As
//! with its uncertainty fence and `start_text_attempt`, admission commits BEFORE
//! one POST; a crash or lost database/Discord reply never grants another send.
//! The immutable system-actor audit fact survives mirror replacement, member
//! erasure and backup/restore. Never prune these facts: they are replay guards,
//! not expiring telemetry. At capacity new reminders fail closed.
//!
//! An event keeps its id when it moves, so that fact alone would also block the
//! new start. Every claim therefore adds one `rsvp.reminder_start` row that names
//! its start. The row only matters until that start passes, so it is deleted
//! soon after two hours and does not count towards the cap.

use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Transaction};

use crate::rsvp::MAX_RSVPS_PER_EVENT;
use crate::scheduled::{format_iso_ms, SCHEDULER_TICK_MS};

const DEFAULT_LEAD_MINUTES: i16 = 15;
/// Default delivery window for a guild without a saved rule.
pub const EVENT_REMINDER_LEAD_MS: u64 = DEFAULT_LEAD_MINUTES as u64 * 60_000;
const EVENT_REMINDER_BATCH_LIMIT: i64 = 2;
/// Replay evidence is retained, not recycled. A full guild stops admission.
const DELIVERY_CAP: i64 = 10_000;

/// Whether the current start of event row `e` may still be claimed at the bound
/// time. The start must have no row of its own. An attempt whose start is not on
/// record, written by a version that kept none, blocks every start for two
/// hours. That is the longest lead `guild_event_tools` allows, so the start it
/// was for has passed by then.
macro_rules! start_is_unclaimed {
    ($now:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM automation_audit_log s
                          WHERE s.id = 'event:reminder:' || e.guild_id || ':' || e.event_id
                                       || ':' || e.starts_at)
             AND NOT EXISTS (
                 SELECT 1 FROM automation_audit_log d
                  WHERE d.id = 'event:reminder:' || e.guild_id || ':' || e.event_id
                    AND d.created_at > ",
            $now,
            "::text::timestamptz - interval '2 hours'
                    AND NOT EXISTS (
                        SELECT 1 FROM automation_audit_log s
                         WHERE s.guild_id = d.guild_id AND s.created_at = d.created_at
                           AND s.target_key = d.target_key AND s.action = 'rsvp.reminder_start'))"
        )
    };
}

/// Scheduled future events of guild `$1` with attendees and a channel, whose
/// reminder is due at `$2` for starts up to `$3`.
macro_rules! due_events {
    () => {
        concat!(
            " FROM scheduled_events e
              WHERE e.guild_id = $1 AND e.status = 'scheduled'
                AND e.channel_id IS NOT NULL AND e.starts_at > $2 AND e.starts_at <= $3
                AND EXISTS (SELECT 1 FROM event_rsvps r
                             WHERE r.guild_id = e.guild_id AND r.event_id = e.event_id
                               AND r.status IN ('going', 'interested'))
                AND ",
            start_is_unclaimed!("$2")
        )
    };
}

/// Id and start of an event. An event that moved is another one here.
pub type EventStart = (String, String);

#[derive(sqlx::FromRow)]
pub struct EventReminder {
    pub event_id: String,
    pub name: String,
    pub starts_at: String,
    pub channel_id: String,
    pub attendees: Vec<String>,
    /// Exact eligible total, not the overflow sentinel in the capped array.
    pub attendee_count: i64,
    /// When the stored event was read from Discord.
    pub read_at: String,
}

/// Only scheduled future events in this guild with attendees and a channel.
/// The candidate batch and attendee array are bounded, even for rows that
/// bypassed RSVP admission. A guild/event-scoped scalar count covers the full
/// eligible roster without loading its members. Completed fences never starve
/// later events.
pub async fn due_event_reminders(
    pool: &PgPool,
    guild: &str,
    now: u64,
) -> Result<Vec<EventReminder>, sqlx::Error> {
    due_event_reminders_among(pool, guild, now, None).await
}

/// [`due_event_reminders`] for these events only, or for all with `None`.
/// The other events take no place in the two-event batch.
/// Give first reminders their last chance before moved events, but only when
/// the guild has room for a first claim. Dispatch rechecks capacity under lock.
pub async fn due_event_reminders_among(
    pool: &PgPool,
    guild: &str,
    now: u64,
    events: Option<&[EventStart]>,
) -> Result<Vec<EventReminder>, sqlx::Error> {
    let lead_ms = reminder_lead_ms(pool, guild).await?;
    let (ids, starts): (Vec<_>, Vec<_>) = events.unwrap_or_default().iter().cloned().unzip();
    sqlx::query_as(concat!(
        "SELECT e.event_id, e.name, e.starts_at, e.channel_id, e.updated_at AS read_at,
                ARRAY(SELECT r.user_id FROM event_rsvps r
                      WHERE r.guild_id = e.guild_id AND r.event_id = e.event_id
                        AND r.status IN ('going', 'interested')
                      ORDER BY r.user_id LIMIT $5) AS attendees,
                (SELECT count(*) FROM event_rsvps r
                  WHERE r.guild_id = e.guild_id AND r.event_id = e.event_id
                    AND r.status IN ('going', 'interested')) AS attendee_count",
        due_events!(),
        " AND ($8 OR (e.event_id, e.starts_at) IN (SELECT * FROM unnest($9::text[], $10::text[])))
          ORDER BY (e.starts_at <= $6
                    AND NOT EXISTS (SELECT 1 FROM automation_audit_log d
                                     WHERE d.id = 'event:reminder:' || e.guild_id || ':' || e.event_id)
                    AND (SELECT count(*) FROM automation_audit_log
                          WHERE guild_id = $1 AND action = 'rsvp.reminder_attempt') < $7) DESC,
                   e.starts_at, e.event_id LIMIT $4"
    ))
    .bind(guild)
    .bind(format_iso_ms(now))
    .bind(format_iso_ms(now.saturating_add(lead_ms)))
    .bind(EVENT_REMINDER_BATCH_LIMIT)
    .bind(MAX_RSVPS_PER_EVENT + 1)
    .bind(format_iso_ms(now.saturating_add(SCHEDULER_TICK_MS)))
    .bind(DELIVERY_CAP)
    .bind(events.is_none())
    .bind(ids)
    .bind(starts)
    .fetch_all(pool)
    .await
}

/// Every event whose reminder is due, with the time when the stored event was read from
/// Discord. Discord allows 100 scheduled events per server.
pub async fn due_event_starts(
    pool: &PgPool,
    guild: &str,
    now: u64,
) -> Result<Vec<(EventStart, String)>, sqlx::Error> {
    let lead_ms = reminder_lead_ms(pool, guild).await?;
    let due: Vec<(String, String, String)> = sqlx::query_as(concat!(
        "SELECT e.event_id, e.starts_at, e.updated_at",
        due_events!(),
        " ORDER BY e.starts_at, e.event_id LIMIT 100"
    ))
    .bind(guild)
    .bind(format_iso_ms(now))
    .bind(format_iso_ms(now.saturating_add(lead_ms)))
    .fetch_all(pool)
    .await?;
    let due = due.into_iter();
    Ok(due
        .map(|(id, start, read_at)| ((id, start), read_at))
        .collect())
}

pub async fn configured_lead_minutes<'e>(
    executor: impl PgExecutor<'e>,
    guild: &str,
) -> Result<i16, sqlx::Error> {
    let lead = sqlx::query_scalar("SELECT lead_minutes FROM guild_event_tools WHERE guild_id = $1")
        .bind(guild)
        .fetch_optional(executor)
        .await?;
    Ok(lead.unwrap_or(DEFAULT_LEAD_MINUTES))
}

async fn reminder_lead_ms<'e>(
    executor: impl PgExecutor<'e>,
    guild: &str,
) -> Result<u64, sqlx::Error> {
    Ok(configured_lead_minutes(executor, guild).await? as u64 * 60_000)
}

async fn lock_guild(connection: &mut PgConnection, guild: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('event_reminders:' || $1, 0))")
        .bind(guild)
        .execute(connection)
        .await?;
    Ok(())
}

/// A guild-bound write admitted against the current membership and purge queue.
pub struct HostEventWrite<'guild> {
    guild: &'guild str,
    tx: Transaction<'static, Postgres>,
}

impl HostEventWrite<'_> {
    /// Run scheduling claim queries on this already-admitted transaction.
    pub fn scheduling_connection(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    pub(crate) fn parts(&mut self) -> (&str, &mut Transaction<'static, Postgres>) {
        (self.guild, &mut self.tx)
    }

    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }
}

/// Serialize host writes with reminder admission and retention's table locks.
/// The queue refuses pending purges. Once retention has deleted membership,
/// a delayed interaction cannot recreate the settings.
/// Supply the interaction's creation time and commit before any network I/O.
pub async fn begin_host_event_write<'guild>(
    pool: &PgPool,
    guild: &'guild str,
    member: &str,
    interaction_ms: i64,
) -> Result<Option<HostEventWrite<'guild>>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Admission must see membership and purge changes that committed before the locks.
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
         SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '3s';
         SET LOCAL idle_in_transaction_session_timeout = '2s';",
    )
    .execute(&mut *tx)
    .await?;
    lock_guild(&mut tx, guild).await?;
    sqlx::query("LOCK TABLE automation_audit_log, guild_event_tools IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    sqlx::query("LOCK TABLE retention_guild_purge_queue IN SHARE MODE")
        .execute(&mut *tx)
        .await?;
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM members WHERE guild_id = $1 AND member_id = $2
                          AND left_at IS NULL
                          AND COALESCE(joined_at, first_message_at, first_voice_at, last_active_at)
                              <= to_timestamp($3::double precision / 1000))
            AND NOT EXISTS (SELECT FROM retention_guild_purge_queue WHERE guild_id = $1)",
    )
    .bind(guild)
    .bind(member)
    .bind(interaction_ms)
    .fetch_one(&mut *tx)
    .await?;
    if active {
        return Ok(Some(HostEventWrite { guild, tx }));
    }
    tx.rollback().await?;
    Ok(None)
}

pub async fn set_lead_minutes(
    write: &mut HostEventWrite<'_>,
    lead: i16,
) -> Result<(), sqlx::Error> {
    let (guild, tx) = write.parts();
    sqlx::query("INSERT INTO guild_event_tools (guild_id, lead_minutes) VALUES ($1, $2)
                 ON CONFLICT (guild_id) DO UPDATE SET lead_minutes = EXCLUDED.lead_minutes, updated_at = now()")
        .bind(guild).bind(lead).execute(&mut **tx).await?;
    Ok(())
}

/// Revalidate the mirror, attendees and time at dispatch, then atomically arm the
/// fence for this start in the existing automation audit log. ONLY a committed
/// new claim authorizes POST; an unknown commit result authorizes nothing.
/// An event's first claim also writes its retained per-(guild,event) fact, so a
/// version that looks for nothing else never sends for that event again. Later
/// starts need no further slot.
/// Serializing guild admission also makes the retained-fence cap race-safe.
/// NULL actor and event-only target contain no member data to erase.
/// This variant uses a supplied reference time; live dispatch must use
/// [`begin_event_reminder_delivery_if`] to account for admission waits.
pub async fn begin_event_reminder_delivery(
    pool: &PgPool,
    guild: &str,
    event: &EventReminder,
    now: u64,
) -> Result<bool, sqlx::Error> {
    begin_event_reminder_delivery_if(pool, guild, event, &|| now, &|| true).await
}

/// Sample the clock after acquiring the connection and guild lock, and ask right
/// before the commit whether the reminder is still `wanted`. Callers must also
/// recheck both after commit, which can itself outlast the event start.
pub async fn begin_event_reminder_delivery_if(
    pool: &PgPool,
    guild: &str,
    event: &EventReminder,
    clock: &impl Fn() -> u64,
    wanted: &impl Fn() -> bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_guild(&mut tx, guild).await?;
    let lead_ms = reminder_lead_ms(&mut *tx, guild).await?;
    let now = clock();
    let inserted = sqlx::query(concat!(
        "WITH claimed AS (
             SELECT e.guild_id, e.event_id, e.starts_at,
                    'event:reminder:' || e.guild_id || ':' || e.event_id AS fact_id
               FROM scheduled_events e
              WHERE e.guild_id = $1 AND e.event_id = $2 AND e.status = 'scheduled'
                AND e.channel_id = $3 AND e.starts_at = $4
                AND e.starts_at > $5 AND e.starts_at <= $6 AND e.name = $7
                AND ARRAY(SELECT r.user_id FROM event_rsvps r
                           WHERE r.guild_id = e.guild_id AND r.event_id = e.event_id
                             AND r.status IN ('going', 'interested')
                           ORDER BY r.user_id LIMIT $10) = $9
                AND (SELECT count(*) FROM event_rsvps r
                      WHERE r.guild_id = e.guild_id AND r.event_id = e.event_id
                        AND r.status IN ('going', 'interested')) = $11
                AND ",
        start_is_unclaimed!("$5"),
        "), first AS (
             INSERT INTO automation_audit_log
               (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
             SELECT fact_id, guild_id, NULL, 'rsvp.reminder_attempt', event_id,
                    'unknown', 'delivery_pending', $5::text::timestamptz
               FROM claimed
              WHERE (SELECT count(*) FROM automation_audit_log
                      WHERE guild_id = $1 AND action = 'rsvp.reminder_attempt') < $8
             ON CONFLICT (id) DO NOTHING
             RETURNING id
         )
         INSERT INTO automation_audit_log
           (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
         SELECT fact_id || ':' || starts_at, guild_id, NULL, 'rsvp.reminder_start', event_id,
                'claimed', NULL, $5::text::timestamptz
           FROM claimed
          WHERE EXISTS (SELECT 1 FROM first)
             OR EXISTS (SELECT 1 FROM automation_audit_log d WHERE d.id = fact_id)
         ON CONFLICT (id) DO NOTHING"
    ))
    .bind(guild)
    .bind(&event.event_id)
    .bind(&event.channel_id)
    .bind(&event.starts_at)
    .bind(format_iso_ms(now))
    .bind(format_iso_ms(now.saturating_add(lead_ms)))
    .bind(&event.name)
    .bind(DELIVERY_CAP)
    .bind(&event.attendees)
    .bind(MAX_RSVPS_PER_EVENT + 1)
    .bind(event.attendee_count)
    .execute(&mut *tx)
    .await?;
    let admitted = inserted.rows_affected() == 1 && wanted();
    if admitted {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(admitted)
}

/// Give back the claim of this start, so that a later run can try again. Only for
/// a POST that the send lane refused: it never reached Discord. The retained fact
/// goes too if this claim wrote it, and stays if an earlier start did.
pub async fn give_back_event_reminder(
    pool: &PgPool,
    guild: &str,
    event: &EventReminder,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_guild(&mut tx, guild).await?;
    sqlx::query(
        "WITH given_back AS (
             DELETE FROM automation_audit_log
              WHERE id = 'event:reminder:' || $1 || ':' || $2 || ':' || $3
                AND action = 'rsvp.reminder_start'
             RETURNING id, guild_id, target_key, created_at
         )
         DELETE FROM automation_audit_log d USING given_back g
          WHERE d.id = 'event:reminder:' || $1 || ':' || $2
            AND d.action = 'rsvp.reminder_attempt'
            AND d.created_at = g.created_at
            AND NOT EXISTS (
                SELECT 1 FROM automation_audit_log s
                 WHERE s.guild_id = g.guild_id AND s.target_key = g.target_key
                   AND s.action = 'rsvp.reminder_start'
                   AND s.created_at = g.created_at
                   AND s.id <> g.id
            )",
    )
    .bind(guild)
    .bind(&event.event_id)
    .bind(&event.starts_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Delete the start rows that no longer block anything. The ten minutes over the
/// longest lead keep a start on record while another host's clock runs behind.
pub async fn delete_passed_reminder_starts(
    pool: &PgPool,
    guild: &str,
    now: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM automation_audit_log
          WHERE guild_id = $1 AND action = 'rsvp.reminder_start'
            AND created_at < $2::text::timestamptz - interval '130 minutes'",
    )
    .bind(guild)
    .bind(format_iso_ms(now))
    .execute(pool)
    .await?;
    Ok(())
}
