//! Retention alerts that wait for delivery (#3310). An alert holds two counts and
//! names no server or member. It is raised after a run's commit from what is still
//! stored: the purge queue, and the deadlines of the purges that were finished. So
//! a failure or a restart at any point only makes the next run raise it. The
//! delivery job deletes it once the receiver has it.

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::retention::DELETION_SLA_HOURS;

/// Raise one alert if this run holds a purge or a purge is late, and no alert covers
/// that yet. Its counts are for the whole run. Call this right after the commit.
pub(crate) async fn raise(conn: &mut PgConnection, held: &[String]) -> Result<(), sqlx::Error> {
    // Purges that finished on time need nothing. They go first and on their own, or a
    // failure below would leave them for a later run, which would find them late.
    sqlx::query("DELETE FROM retention_finished_purges WHERE due_at >= statement_timestamp()")
        .execute(&mut *conn)
        .await?;
    // A return that is deleting its row right now needs no alert, so do not wait.
    sqlx::query(
        "WITH deadline AS MATERIALIZED (
             SELECT statement_timestamp() - make_interval(hours => $2::int) AS passed
         ), finished_late AS (
             DELETE FROM retention_finished_purges WHERE due_at < statement_timestamp()
             RETURNING 1
         ), news AS (
             SELECT guild_id, guild_id = ANY($1) AS held, enqueued_at < passed AS late
             FROM retention_guild_purge_queue AS queue, deadline
             WHERE (guild_id = ANY($1) AND NOT alerted_unconfirmed)
                OR (enqueued_at < passed AND NOT alerted_overdue)
             FOR UPDATE OF queue SKIP LOCKED
         ), covered AS (
             UPDATE retention_guild_purge_queue AS queue
             SET alerted_unconfirmed = alerted_unconfirmed OR held,
                 alerted_overdue = alerted_overdue OR late
             FROM news WHERE queue.guild_id = news.guild_id
             RETURNING 1
         )
         INSERT INTO retention_alerts (guild_purges_unconfirmed, guild_purges_overdue)
         SELECT cardinality($1),
                (SELECT count(*) FROM finished_late)
                + (SELECT count(*) FROM retention_guild_purge_queue, deadline
                   WHERE enqueued_at < passed)
         WHERE EXISTS (SELECT FROM finished_late) OR EXISTS (SELECT FROM covered)",
    )
    .bind(held)
    .bind(DELETION_SLA_HOURS)
    .execute(&mut *conn)
    .await?;
    Ok(())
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

/// Lease up to four due alerts to one delivery. The lease outlasts the 45 seconds that
/// the job may take, and ends before the next pass. A pass that skipped an alert would
/// count as a success and hide that the receiver is down. An alert that is not newer
/// than `after` waits for a person and takes no place here.
pub async fn claim(
    pool: &PgPool,
    after: Option<OffsetDateTime>,
) -> Result<Vec<DueAlert>, sqlx::Error> {
    sqlx::query_as(
        "WITH due AS (
             SELECT id FROM retention_alerts
             WHERE next_attempt_at <= clock_timestamp() AND ($1 IS NULL OR created_at > $1)
             ORDER BY next_attempt_at, id LIMIT 4 FOR UPDATE SKIP LOCKED
         )
         UPDATE retention_alerts AS alert
         SET next_attempt_at = clock_timestamp() + interval '50 seconds'
         FROM due WHERE alert.id = due.id
         RETURNING alert.id::text, created_at, guild_purges_unconfirmed, guild_purges_overdue",
    )
    .bind(after)
    .fetch_all(pool)
    .await
}

/// Is there an alert that is not newer than `after`?
pub async fn any_left_behind(pool: &PgPool, after: OffsetDateTime) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM retention_alerts WHERE created_at <= $1)")
        .bind(after)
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
