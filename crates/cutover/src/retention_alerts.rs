//! Retention alerts that wait for delivery (#3310). An alert holds two counts and
//! names no server or member. A run writes down what it is about to ask before it asks
//! it, and settles that in the statement that stores the alert. So if anything fails or
//! stops in between, the next run raises the alert, even if the purge is gone by then.
//! A return renames its row in the queue so that it says whether it was in time and names
//! no server, or says that in the checks if the queue does not take it. The next run
//! settles and deletes it.
//! The delivery job deletes an alert once the receiver has it.

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::retention::DELETION_SLA_HOURS;

/// The removals that one run may ask about, by `removal_id`.
#[derive(Default)]
pub(crate) struct Checks {
    /// `None` if the run could not write them down. It must not ask then.
    pub(crate) asked: Option<Vec<String>>,
    /// Those for which the bot was not confirmed gone.
    pub(crate) held: Vec<String>,
    /// Those of them where the bot is known to be in the server, so nothing is late.
    pub(crate) inside: Vec<String>,
}

impl Checks {
    /// Write down every queued purge. One that an earlier run asked about without
    /// storing the answer now counts as unconfirmed. One that a return has settled here
    /// since this read the queue is left alone.
    pub(crate) async fn begin(&mut self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        let asked = sqlx::query_scalar(
            "INSERT INTO retention_purge_checks AS known (removal_id, due_at, unconfirmed)
             SELECT removal_id, enqueued_at + make_interval(hours => $1::int), 'asked'
             FROM retention_guild_purge_queue WHERE NOT starts_with(guild_id, 'returned:')
             ON CONFLICT (removal_id) DO UPDATE SET
                 due_at = excluded.due_at,
                 unconfirmed = CASE known.unconfirmed
                     WHEN 'no' THEN 'asked' WHEN 'asked' THEN 'yes' ELSE known.unconfirmed END
             WHERE NOT known.finished
             RETURNING removal_id::text",
        )
        .bind(DELETION_SLA_HOURS)
        .fetch_all(conn)
        .await?;
        self.asked = Some(asked);
        Ok(())
    }

    /// Store what the run found out, and one alert if any of it is news. The alert's
    /// counts are for the whole run. `just_committed` means that the purges which this
    /// run finished and which are late by now were late when they finished.
    pub(crate) async fn settle(
        &self,
        conn: &mut PgConnection,
        just_committed: bool,
    ) -> Result<(), sqlx::Error> {
        let asked = self.asked.as_deref().unwrap_or_default();
        // Say this first and on its own, or a failure below would leave these purges
        // for a later run, which could not tell when they finished.
        sqlx::query(
            "UPDATE retention_purge_checks
             SET due_at = CASE WHEN due_at < statement_timestamp()
                          THEN '-infinity'::timestamptz ELSE 'infinity' END
             WHERE finished AND isfinite(due_at)
                 AND (due_at >= statement_timestamp() OR removal_id = ANY($1::text[]::uuid[]))",
        )
        .bind(if just_committed { asked } else { &[] })
        .execute(&mut *conn)
        .await?;
        // A return may be replacing a queue row right now. This locks no row of a server
        // that still waits, so neither waits for the other. A purge that is past its
        // deadline and gone without a word from a run or a return may have been late.
        sqlx::query(
            "WITH queue AS (
                 SELECT removal_id, starts_with(guild_id, 'returned:') AS returned,
                        starts_with(guild_id, 'returned:late:') AS returned_late
                 FROM retention_guild_purge_queue
             ), found AS MATERIALIZED (
                 SELECT removal_id, returned, COALESCE(overdue_alerted, FALSE) AS overdue_alerted,
                        removal_id = ANY($1::text[]::uuid[]) AS held,
                        COALESCE(unconfirmed = 'yes' OR (unconfirmed = 'asked'
                            AND (removal_id = ANY($1::text[]::uuid[])
                                 OR NOT removal_id = ANY($2::text[]::uuid[]))), FALSE)
                            OR (returned IS NULL AND NOT overdue_alerted AND isfinite(due_at)
                                AND due_at < statement_timestamp()) AS doubted,
                        CASE WHEN returned THEN returned_late AND overdue_alerted IS NOT TRUE
                             WHEN NOT returned THEN due_at < statement_timestamp()
                                 AND NOT removal_id = ANY($3::text[]::uuid[])
                             ELSE due_at = '-infinity' END AS late
                 FROM retention_purge_checks FULL JOIN queue USING (removal_id)
                 WHERE due_at IS NOT NULL OR returned
             ), kept AS (
                 UPDATE retention_purge_checks AS known
                 SET unconfirmed = CASE WHEN doubted THEN 'alerted'
                         WHEN unconfirmed = 'asked' THEN 'no' ELSE unconfirmed END,
                     overdue_alerted = known.overdue_alerted OR late
                 FROM found WHERE known.removal_id = found.removal_id AND NOT returned
             ), closed AS (
                 DELETE FROM retention_purge_checks AS known USING found
                 WHERE known.removal_id = found.removal_id AND returned IS NOT FALSE
             ), taken AS (
                 DELETE FROM retention_guild_purge_queue AS queue USING found
                 WHERE queue.removal_id = found.removal_id AND found.returned
             )
             INSERT INTO retention_alerts (guild_purges_unconfirmed, guild_purges_overdue)
             SELECT count(*) FILTER (WHERE held OR doubted), count(*) FILTER (WHERE late)
             FROM found HAVING bool_or(doubted OR (late AND NOT overdue_alerted))",
        )
        .bind(&self.held)
        .bind(asked)
        .bind(&self.inside)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}

/// An alert that is due.
#[derive(sqlx::FromRow)]
pub struct DueAlert {
    pub id: String,
    pub created_at: OffsetDateTime,
    guild_purges_unconfirmed: i64,
    guild_purges_overdue: i64,
}

impl DueAlert {
    /// The same bytes on every attempt. The receiver refuses an ID that it knows
    /// with another body.
    #[must_use]
    pub fn body(&self) -> String {
        format!(
            r#"{{"guild_purges_unconfirmed":{},"guild_purges_overdue":{}}}"#,
            self.guild_purges_unconfirmed, self.guild_purges_overdue
        )
    }
}

/// When an alert may have been created if the job may send it: after the first time, and
/// not after the second.
pub type Sendable = (OffsetDateTime, OffsetDateTime);

/// When a pass begins, by the database's clock.
pub async fn begin(pool: &PgPool) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await
}

/// Lease the next due alert to the pass that began at `began`: the oldest one, or the one
/// that has waited longest for a try, a new one first. All leases of a pass end 50 seconds
/// after it began, so it tries no alert twice. That outlasts the 45 seconds that the job
/// may take, and is over before the next pass. A pass that skipped an alert would count as
/// a success and hide that the receiver is down. An alert that was not created within
/// `sendable` waits for a person and takes no place here.
pub async fn claim(
    pool: &PgPool,
    sendable: Option<Sendable>,
    began: OffsetDateTime,
    oldest: bool,
) -> Result<Option<DueAlert>, sqlx::Error> {
    sqlx::query_as(
        "WITH due AS (
             SELECT id FROM retention_alerts
             WHERE next_attempt_at <= $3
                 AND ($1 IS NULL OR (created_at > $1 AND created_at <= $2))
             ORDER BY CASE WHEN $4 THEN created_at END,
                      next_attempt_at > created_at + interval '1 second', next_attempt_at, id
             LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         UPDATE retention_alerts AS alert SET next_attempt_at = $3 + interval '50 seconds'
         FROM due WHERE alert.id = due.id
         RETURNING alert.id::text, created_at, guild_purges_unconfirmed, guild_purges_overdue",
    )
    .bind(sendable.map(|(after, _)| after))
    .bind(sendable.map(|(_, until)| until))
    .bind(began)
    .bind(oldest)
    .fetch_optional(pool)
    .await
}

/// Is there an alert that was not created within `sendable`?
pub async fn any_left_behind(pool: &PgPool, (after, until): Sendable) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM retention_alerts WHERE created_at <= $1 OR created_at > $2)",
    )
    .bind(after)
    .bind(until)
    .fetch_one(pool)
    .await
}

/// The receiver has it, so nothing needs to be kept.
pub async fn acknowledge(pool: &PgPool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM retention_alerts WHERE id = $1::uuid")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
