//! Retention alerts that wait for delivery (#3310). An alert holds two counts and
//! names no server or member. The run that holds or finishes the purges adds it in
//! its own transaction. The delivery job deletes it once the receiver has it.

use std::time::Instant;

use sqlx::{Connection, PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use two_bot_core::error_chain::db_cause;

use crate::retention::DELETION_SLA_HOURS;

/// No commit takes longer, because the retention job stops a run after two minutes.
const COMMIT_SECS: f64 = 120.0;

/// A purge that this run finished.
#[derive(sqlx::FromRow)]
pub(crate) struct FinishedPurge {
    pub(crate) guild_id: String,
    /// Until its deadline, when the database got the query.
    secs_left: f64,
    alerted_overdue: bool,
}

impl FinishedPurge {
    fn late(&self, secs: f64) -> bool {
        self.secs_left < secs
    }
}

/// An alert about purges whose deadline can pass while the run commits. It counts
/// them as late and waits, so it still goes out if the process stops here.
pub(crate) struct OpenAlert {
    id: String,
    next_attempt_at: OffsetDateTime,
    /// Without those purges.
    news: bool,
    queued_overdue: i64,
    finished: Vec<FinishedPurge>,
    asked: Instant,
}

/// Add an alert if this run holds a purge, or a purge is late, and no alert covers
/// that yet. Counts are for the whole run. `asked` is from just before the query
/// that returned `finished`. A failure here must not undo the deletions.
pub(crate) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    held: &[String],
    finished: Vec<FinishedPurge>,
    asked: Instant,
) -> Result<Option<OpenAlert>, sqlx::Error> {
    let mut savepoint = tx.begin().await?;
    match add(&mut savepoint, held, finished, asked).await {
        Ok(open) => {
            savepoint.commit().await?;
            Ok(open)
        }
        Err(error) => {
            savepoint.rollback().await?;
            tracing::warn!(cause = db_cause(&error), "retention alert not recorded");
            Ok(None)
        }
    }
}

async fn add(
    tx: &mut Transaction<'_, Postgres>,
    held: &[String],
    finished: Vec<FinishedPurge>,
    asked: Instant,
) -> Result<Option<OpenAlert>, sqlx::Error> {
    // A return that is deleting its row right now needs no alert, so do not wait.
    let (covered, queued_overdue): (i64, i64) = sqlx::query_as(
        "WITH deadline AS MATERIALIZED (
             SELECT clock_timestamp() - make_interval(hours => $2::int) AS passed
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
         SELECT (SELECT count(*) FROM covered),
                (SELECT count(*) FROM retention_guild_purge_queue, deadline
                 WHERE enqueued_at < passed)",
    )
    .bind(held)
    .bind(DELETION_SLA_HOURS)
    .fetch_one(&mut **tx)
    .await?;
    let now = asked.elapsed().as_secs_f64();
    let late = finished.iter().filter(|purge| purge.late(now)).count();
    let maybe_late = finished
        .iter()
        .filter(|purge| purge.late(now + COMMIT_SECS))
        .count();
    let news = covered > 0
        || finished
            .iter()
            .any(|purge| purge.late(now) && !purge.alerted_overdue);
    let open = maybe_late > late;
    if !news && !open {
        return Ok(None);
    }
    let (id, next_attempt_at) = sqlx::query_as(
        "INSERT INTO retention_alerts
             (guild_purges_unconfirmed, guild_purges_overdue, next_attempt_at)
         VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3))
         RETURNING id::text, next_attempt_at",
    )
    .bind(held.len() as i64)
    .bind(queued_overdue + maybe_late as i64)
    .bind(if open { COMMIT_SECS } else { 0.0 })
    .fetch_one(&mut **tx)
    .await?;
    Ok(open.then_some(OpenAlert {
        id,
        next_attempt_at,
        news,
        queued_overdue,
        finished,
        asked,
    }))
}

impl OpenAlert {
    /// Correct the alert after the commit and let it go out, or drop it if every
    /// purge was on time. This does nothing once a delivery has claimed it.
    pub(crate) async fn close(self, pool: &PgPool) -> Result<(), sqlx::Error> {
        let now = self.asked.elapsed().as_secs_f64();
        let late = self.finished.iter().filter(|purge| purge.late(now));
        let news = self.news || late.clone().any(|purge| !purge.alerted_overdue);
        let query = if news {
            sqlx::query(
                "UPDATE retention_alerts
                 SET guild_purges_overdue = $3, next_attempt_at = clock_timestamp()
                 WHERE id = $1::uuid AND next_attempt_at = $2",
            )
            .bind(self.id)
            .bind(self.next_attempt_at)
            .bind(self.queued_overdue + late.count() as i64)
        } else {
            sqlx::query("DELETE FROM retention_alerts WHERE id = $1::uuid AND next_attempt_at = $2")
                .bind(self.id)
                .bind(self.next_attempt_at)
        };
        query.execute(pool).await?;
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

/// Lease up to four due alerts to one delivery. The lease outlasts the 45 seconds that
/// the job may take, and ends before the next pass. A pass that skipped an alert would
/// count as a success and hide that the receiver is down.
pub async fn claim(pool: &PgPool) -> Result<Vec<DueAlert>, sqlx::Error> {
    sqlx::query_as(
        "WITH due AS (
             SELECT id FROM retention_alerts WHERE next_attempt_at <= clock_timestamp()
             ORDER BY next_attempt_at, id LIMIT 4 FOR UPDATE SKIP LOCKED
         )
         UPDATE retention_alerts AS alert
         SET next_attempt_at = clock_timestamp() + interval '50 seconds'
         FROM due WHERE alert.id = due.id
         RETURNING alert.id::text, created_at, guild_purges_unconfirmed, guild_purges_overdue",
    )
    .fetch_all(pool)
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

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_testsupport::TestDatabase;

    /// The process stops between the commit and the correction.
    #[tokio::test]
    async fn an_open_alert_goes_out_without_its_correction() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
            eprintln!("SKIP open retention alert test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let migrator = sqlx::migrate!("./migrations");
        let db = TestDatabase::create(&url, &migrator).await.unwrap();
        let pool = db.pool();
        let purge = FinishedPurge {
            guild_id: "555555555555555555".into(),
            secs_left: 1.0,
            alerted_overdue: false,
        };
        let mut tx = pool.begin().await.unwrap();
        let open = record(&mut tx, &[], vec![purge], Instant::now()).await;
        assert!(open.unwrap().is_some());
        tx.commit().await.unwrap();
        assert!(claim(pool).await.unwrap().is_empty());

        sqlx::query(
            "UPDATE retention_alerts SET next_attempt_at = next_attempt_at - interval '2 minutes'",
        )
        .execute(pool)
        .await
        .unwrap();
        let due = claim(pool).await.unwrap();
        let bodies: Vec<String> = due.iter().map(DueAlert::body).collect();
        let body = r#"{"guild_purges_unconfirmed":0,"guild_purges_overdue":1}"#;
        assert_eq!(bodies, [body]);
        db.close().await.unwrap();
    }
}
