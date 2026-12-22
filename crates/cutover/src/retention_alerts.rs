//! Retention alerts that wait for delivery (#3310). An alert holds two counts and
//! names no server or member. A run writes down what it is about to ask before it asks
//! it, and settles that in the statement that stores the alert. So if anything fails or
//! stops in between, the next run raises the alert, even if the purge is gone by then.
//! A return that takes the purge away notes whether it was in time.
//! The delivery job deletes an alert once the receiver has it.

use sqlx::{Connection, PgConnection, PgPool};
use time::OffsetDateTime;

use two_bot_core::error_chain::db_cause;

use crate::retention::DELETION_SLA_HOURS;

/// The removals that one run may ask about, by `removal_id`.
#[derive(Default)]
pub(crate) struct Checks {
    /// `None` if the run could not write them down. It must not ask then.
    pub(crate) asked: Option<Vec<String>>,
    /// Those for which the bot was not confirmed gone.
    pub(crate) held: Vec<String>,
}

impl Checks {
    /// Write down every queued purge. One that an earlier run asked about without
    /// storing the answer now counts as unconfirmed.
    pub(crate) async fn begin(&mut self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        let asked = sqlx::query_scalar(
            "INSERT INTO retention_purge_checks AS known (removal_id, due_at, unconfirmed, overdue)
             SELECT removal_id, due_at, 'asked',
                    CASE WHEN due_at < statement_timestamp() THEN 'yes' ELSE 'no' END
             FROM retention_guild_purge_queue
             CROSS JOIN LATERAL (SELECT enqueued_at + make_interval(hours => $1::int)) AS due(due_at)
             ON CONFLICT (removal_id) DO UPDATE SET
                 due_at = excluded.due_at,
                 unconfirmed = CASE known.unconfirmed
                     WHEN 'no' THEN 'asked' WHEN 'asked' THEN 'yes' ELSE known.unconfirmed END,
                 overdue = CASE known.overdue WHEN 'no' THEN excluded.overdue ELSE known.overdue END
             RETURNING removal_id::text",
        )
        .bind(DELETION_SLA_HOURS)
        .fetch_all(conn)
        .await?;
        self.asked = Some(asked);
        Ok(())
    }

    /// Store what the run found out, and one alert if any of it is news. The alert's
    /// counts are for the whole run. Call this right after the commit.
    pub(crate) async fn settle(&self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        // Say this first and on its own, or a failure below would leave these purges
        // for a later run, which would find them late.
        sqlx::query(
            "UPDATE retention_purge_checks SET due_at = 'infinity'
             WHERE finished AND due_at >= statement_timestamp()",
        )
        .execute(&mut *conn)
        .await?;
        // A return may be deleting a queue row right now. This takes no lock on the
        // queue, so neither waits for the other. A purge that is gone, but neither
        // finished nor noted as in time, is late.
        sqlx::query(
            "WITH found AS MATERIALIZED (
                 SELECT known.removal_id, overdue AS overdue_before,
                        queue.removal_id IS NOT NULL AS queued,
                        known.removal_id = ANY($1::text[]::uuid[]) AS held,
                        unconfirmed = 'yes' OR (unconfirmed = 'asked'
                            AND (known.removal_id = ANY($1::text[]::uuid[])
                                 OR NOT known.removal_id = ANY($2::text[]::uuid[]))) AS doubted,
                        overdue = 'yes' OR (due_at < statement_timestamp()
                            AND (finished OR queue.removal_id IS NOT NULL
                                 OR overdue = 'no')) AS late
                 FROM retention_purge_checks AS known
                 LEFT JOIN retention_guild_purge_queue AS queue USING (removal_id)
             ), kept AS (
                 UPDATE retention_purge_checks AS known
                 SET unconfirmed = CASE WHEN doubted THEN 'alerted'
                         WHEN unconfirmed = 'asked' THEN 'no' ELSE unconfirmed END,
                     overdue = CASE WHEN late THEN 'alerted' ELSE overdue END
                 FROM found WHERE known.removal_id = found.removal_id AND queued
             ), closed AS (
                 DELETE FROM retention_purge_checks AS known
                 USING found WHERE known.removal_id = found.removal_id AND NOT queued
             )
             INSERT INTO retention_alerts (guild_purges_unconfirmed, guild_purges_overdue)
             SELECT count(*) FILTER (WHERE held OR doubted), count(*) FILTER (WHERE late)
             FROM found HAVING bool_or(doubted OR (late AND overdue_before <> 'alerted'))",
        )
        .bind(&self.held)
        .bind(self.asked.as_deref().unwrap_or_default())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}

/// A purge that a return took out of the queue.
#[derive(sqlx::FromRow)]
pub(crate) struct Returned {
    removal_id: Option<String>,
    due_at: OffsetDateTime,
    late: bool,
}

impl Returned {
    /// Note in the return's transaction whether it was in time, for [`Checks::settle`].
    /// A failure must not stop the return. Without the note, the next run takes a purge
    /// that an earlier one wrote down for late.
    pub(crate) async fn note(&self, tx: &mut PgConnection) {
        let noted: Result<(), sqlx::Error> = async {
            let mut note = tx.begin().await?;
            let write = if self.late {
                sqlx::query(
                    "INSERT INTO retention_purge_checks AS known
                         (removal_id, due_at, unconfirmed, overdue)
                     VALUES ($1::uuid, $2, 'no', 'yes')
                     ON CONFLICT (removal_id) DO UPDATE SET overdue = 'yes'
                     WHERE known.overdue = 'no'",
                )
                .bind(&self.removal_id)
                .bind(self.due_at)
            } else {
                sqlx::query(
                    "UPDATE retention_purge_checks SET due_at = 'infinity'
                     WHERE removal_id = $1::uuid",
                )
                .bind(&self.removal_id)
            };
            write.execute(&mut *note).await?;
            note.commit().await
        }
        .await;
        if let Err(error) = noted {
            if self.late {
                two_bot_core::metrics::global().set_retention_alert_unrecorded(true);
            }
            tracing::warn!(
                cause = db_cause(&error),
                late = self.late,
                "retention return not noted, the server is kept"
            );
        }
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

/// Lease up to four due alerts to one delivery. The lease outlasts the 45 seconds that
/// the job may take, and ends before the next pass. A pass that skipped an alert would
/// count as a success and hide that the receiver is down. An alert that was not created
/// within `sendable` waits for a person and takes no place here.
pub async fn claim(
    pool: &PgPool,
    sendable: Option<Sendable>,
) -> Result<Vec<DueAlert>, sqlx::Error> {
    sqlx::query_as(
        "WITH due AS (
             SELECT id FROM retention_alerts
             WHERE next_attempt_at <= clock_timestamp()
                 AND ($1 IS NULL OR (created_at > $1 AND created_at <= $2))
             ORDER BY next_attempt_at, id LIMIT 4 FOR UPDATE SKIP LOCKED
         )
         UPDATE retention_alerts AS alert
         SET next_attempt_at = clock_timestamp() + interval '50 seconds'
         FROM due WHERE alert.id = due.id
         RETURNING alert.id::text, created_at, guild_purges_unconfirmed, guild_purges_overdue",
    )
    .bind(sendable.map(|(after, _)| after))
    .bind(sendable.map(|(_, until)| until))
    .fetch_all(pool)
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
