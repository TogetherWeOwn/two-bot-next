//! Aggregate-only reading of the deletion queues and level role choices,
//! through the read-only plan binding.
//!
//! The retention log reports what one run did, so a run that finishes 25 of 60
//! requests logs zero deferrals while 35 stay pending. This reads the queues
//! themselves. A reading never turns missing evidence into zero: an unreadable
//! queue fails, and an empty choice table is `unknown`, because erasing a
//! member deletes their choice and leaves no trace of it.

use super::{
    connect, refuse, refuse_migrator_member_plan_login, tls_policy_from_env, validate_request,
    verify_target, Request, RunError, READ_ONLY_ROLE,
};
use serde_json::{json, Value};
use sqlx::{types::time::OffsetDateTime, PgPool};
use std::sync::{atomic::AtomicUsize, Arc};

/// The choice table's migration, by its ledger description.
const CHOICES_MIGRATION: &str = "member level role choices";
pub(super) const MAX_CLOCK_SKEW_SECS: f64 = 60.0;

/// Both queues and the migration ledger in one statement. It is the first query
/// of the transaction, so it also fixes the snapshot, and `as_of` is read after
/// the snapshot: a request it can see was never made later than `as_of`.
/// Ages round up to whole minutes, so a queued request never reads as age zero.
const QUEUES: &str = "
WITH clock AS MATERIALIZED (SELECT clock_timestamp() AS as_of),
deletions AS (
    SELECT count(*) AS pending, min(requested_at) AS oldest, max(requested_at) AS newest
    FROM public.retention_deletion_requests WHERE status = 'pending'
),
purges AS (
    SELECT count(*) AS pending, min(enqueued_at) AS oldest, max(enqueued_at) AS newest
    FROM public.retention_guild_purge_queue WHERE NOT starts_with(guild_id, 'returned:')
)
SELECT to_char(as_of AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS as_of,
    abs(extract(epoch FROM as_of - $1))::float8 AS clock_skew_secs,
    pg_is_in_recovery() AS replica,
    COALESCE(GREATEST(deletions.newest, purges.newest) > as_of, false) AS future_request,
    deletions.pending AS deletions,
    ceil(extract(epoch FROM as_of - deletions.oldest) / 60)::bigint AS deletions_age,
    purges.pending AS purges,
    ceil(extract(epoch FROM as_of - purges.oldest) / 60)::bigint AS purges_age,
    EXISTS (
        SELECT FROM public._sqlx_migrations WHERE success AND description = $2
    ) AS choices_migrated,
    EXISTS (
        SELECT FROM unnest(ARRAY[current_user, session_user]) AS login,
            unnest(ARRAY['public.retention_deletion_requests',
                         'public.retention_guild_purge_queue']) AS relation
        WHERE has_table_privilege(login, relation, 'INSERT, UPDATE, DELETE, TRUNCATE')
    ) AS can_write
FROM clock, deletions, purges";

#[derive(sqlx::FromRow)]
struct Queues {
    as_of: String,
    clock_skew_secs: f64,
    replica: bool,
    future_request: bool,
    deletions: i64,
    deletions_age: Option<i64>,
    purges: i64,
    purges_age: Option<i64>,
    choices_migrated: bool,
    can_write: bool,
}

/// Read the counts once. Every failure is a fixed message without a count.
pub async fn run_deletion_status(req: &Request) -> Result<Value, RunError> {
    if req.apply {
        return refuse("deletion status only reads; it never runs with --apply");
    }
    validate_request(req)?;
    let options = verify_target(req, tls_policy_from_env()?)?;
    let pool = connect(options, READ_ONLY_ROLE, Arc::new(AtomicUsize::new(0))).await?;
    let result = read(req, &pool).await;
    pool.close().await;
    result
}

/// One read-only snapshot through the plan login.
pub(super) async fn snapshot(pool: &PgPool) -> Result<sqlx::PgTransaction<'static>, RunError> {
    let mut tx = pool.begin().await.map_err(unreadable)?;
    // row_security = off makes a hidden row an error instead of a lower count.
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
         SET LOCAL row_security = off;
         SET LOCAL lock_timeout = '2s';
         SET LOCAL statement_timeout = '15s';
         SET LOCAL search_path = pg_catalog, pg_temp;",
    )
    .execute(&mut *tx)
    .await
    .map_err(unreadable)?;
    refuse_migrator_member_plan_login(&mut tx).await?;
    Ok(tx)
}

async fn read(req: &Request, pool: &PgPool) -> Result<Value, RunError> {
    let mut tx = snapshot(pool).await?;
    let queues: Queues = sqlx::query_as(QUEUES)
        .bind(OffsetDateTime::now_utc())
        .bind(CHOICES_MIGRATION)
        .fetch_one(&mut *tx)
        .await
        .map_err(unreadable)?;
    if queues.replica {
        return refuse("a replica can be stale; read the primary");
    }
    if queues.can_write {
        return refuse("the login can write the deletion queues; use the read-only plan login");
    }
    if queues.clock_skew_secs > MAX_CLOCK_SKEW_SECS || queues.future_request {
        return refuse("the database clock cannot be trusted for request ages");
    }
    let (choices, rows) = choices(&mut tx, queues.choices_migrated).await?;
    tx.rollback().await.map_err(unreadable)?;
    Ok(json!({
        "report": "deletion-status",
        "target": req.target.as_str(),
        "source_sha": req.source_sha,
        "as_of": queues.as_of,
        "member_deletions": {"pending": queues.deletions, "oldest_age_minutes": queues.deletions_age},
        "guild_purges": {"pending": queues.purges, "oldest_age_minutes": queues.purges_age},
        "level_role_choices": {"state": choices, "rows": rows},
    }))
}

/// Whether saved choices rule out a build that does not enforce them.
async fn choices(
    tx: &mut sqlx::PgTransaction<'_>,
    migrated: bool,
) -> Result<(&'static str, Option<i64>), RunError> {
    let (exists, readable): (bool, bool) = sqlx::query_as(
        "SELECT choices IS NOT NULL, COALESCE(has_table_privilege(choices, 'SELECT'), false)
         FROM to_regclass('public.member_level_role_choices') AS choices",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(unreadable)?;
    // to_regclass sees a table committed after the snapshot; the ledger does not.
    if exists != migrated {
        return refuse("the choice table and its migration record disagree; read again");
    }
    if !exists {
        return Ok(("pre_migration", None));
    }
    if !readable {
        return Ok(("unavailable", None));
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM public.member_level_role_choices")
        .fetch_one(&mut **tx)
        .await
        .map_err(unreadable)?;
    let state = if rows > 0 {
        "precludes_rollback"
    } else {
        "unknown"
    };
    Ok((state, Some(rows)))
}

pub(super) fn unreadable(error: sqlx::Error) -> RunError {
    let code = error
        .as_database_error()
        .and_then(|database| database.code().map(std::borrow::Cow::into_owned))
        .unwrap_or_else(|| "connection".to_owned());
    RunError::Failed(format!("database unreadable [cause={code}]"), Value::Null)
}
