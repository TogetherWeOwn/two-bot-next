#![cfg(test)]

//! Acceptance contract: aggregate-expiry passes are bounded and advance.
//!
//! The retention tick currently lists every stale guild in one unbounded
//! fetch and visits them sequentially, aborting on the first guild whose
//! delete fails. These tests pin the required behaviour at the real
//! retention job boundary (no invented store API):
//!
//! - Each pass visits a bounded page of candidate guilds, never the whole
//!   eligible list when the list exceeds the page, and consecutive passes
//!   advance past already visited guilds instead of restarting at the
//!   first page. This must hold in dry-run mode too, where nothing is
//!   deleted and only an advancing cursor can make progress. A cursor
//!   that resets every pass (the mutation this file guards) can never
//!   report `guilds_deferred=0` while visiting fewer than all guilds.
//! - Every sweep event (`game_activity_aggregate_expiry`) carries, beside
//!   the existing `stale_rows`/`horizon_days`/`mode`:
//!   `guilds_visited` (candidate guilds visited this pass),
//!   `guilds_deferred` (eligible candidate guilds still after the visited
//!   page; zero only when the pass reached the end of the eligible list).
//!   `stale_rows` counts only rows expired (execute) or previewed
//!   (dry-run) in the visited guilds this pass. These are counts only:
//!   no per-guild metric labels.
//! - Dry-run totals are a same-predicate preview of the visited page,
//!   not a promise of an exact future delete count under concurrent
//!   writes; the sums asserted here are over a quiescent fixture.
//! - One guild's bounded delete failure retains its rows for a later
//!   retry but cannot starve later guilds across passes.
//! - An oversized guild is expired in bounded per-pass row batches
//!   across passes without losing its remaining stale rows.
//! - The retention horizon, per-guild delete predicate, dry-run versus
//!   execute behaviour and fresh-row protection are unchanged.
//!
//! Successive passes invoke the same registered job action, exactly as
//! the supervisor invokes one registered job per tick, so continuation
//! state may live wherever the implementation keeps it. Disposable
//! database only; no wall-clock timing assertions.

use super::database::{database, RUNTIME_LOCK};
use super::*;
use sqlx::PgPool;

fn guild_id(index: u64) -> String {
    format!("8{index:017}")
}

/// One registered retention job, invoked pass after pass.
struct Passes {
    action: jobs::JobAction,
}

impl Passes {
    fn new(pool: &PgPool, mode: RetentionMode) -> Self {
        Self {
            action: job(pool.clone(), mode).action,
        }
    }

    async fn pass(&self) -> (Result<(), ErrorClass>, String) {
        let capture = crate::tracing_capture::global();
        let offset = capture.text().len();
        let result = tokio::time::timeout(Duration::from_secs(30), (self.action)())
            .await
            .expect("retention pass must complete within fixture deadline");
        (result, capture.text()[offset..].to_owned())
    }
}

async fn seed_guild(pool: &PgPool, guild: &str, stale: u64, fresh: u64) {
    for j in 0..stale {
        sqlx::query(
            "INSERT INTO game_activity_guild_aggregates \
             (guild_id, game, total_play_ms, in_voice_ms, session_count, updated_at) \
             VALUES ($1, $2, 600000, 0, 1, now() - make_interval(days => 100))",
        )
        .bind(guild)
        .bind(format!("Stale-{j}"))
        .execute(pool)
        .await
        .unwrap();
    }
    for j in 0..fresh {
        sqlx::query(
            "INSERT INTO game_activity_guild_aggregates \
             (guild_id, game, total_play_ms, in_voice_ms, session_count) \
             VALUES ($1, $2, 600000, 0, 1)",
        )
        .bind(guild)
        .bind(format!("Fresh-{j}"))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn stale_rows_in(pool: &PgPool, guilds: &[String]) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates \
         WHERE guild_id = ANY($1) AND updated_at < now() - make_interval(days => 90)",
    )
    .bind(guilds)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn fresh_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates \
         WHERE updated_at >= now() - make_interval(days => 90)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A persistently failing early guild cannot starve later guilds: across
/// repeated execute passes the later guilds are expired, the failing
/// guild's stale row is retained (never reported as expired), and once
/// the failure clears a later pass expires it too.
#[tokio::test]
async fn aggregate_expiry_failing_early_guild_cannot_starve_later_guilds() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let failing = guild_id(1);
    let later: Vec<String> = (2..=6).map(guild_id).collect();
    seed_guild(pool, &failing, 1, 1).await;
    for guild in &later {
        seed_guild(pool, guild, 1, 0).await;
    }
    assert!(
        failing.bytes().all(|b| b.is_ascii_digit()),
        "fixture guild id is interpolated into DDL below"
    );
    // SAFETY: only the digit-guarded fixture guild id interpolates.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION aggregate_paging_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'synthetic aggregate delete refusal'; END $$; \
         CREATE TRIGGER aggregate_paging_refuse BEFORE DELETE \
         ON game_activity_guild_aggregates FOR EACH ROW \
         WHEN (OLD.guild_id = '{failing}') EXECUTE FUNCTION aggregate_paging_refuse();"
    )))
    .execute(pool)
    .await
    .unwrap();

    let execute = Passes::new(pool, RetentionMode::Execute);
    let mut later_cleared = false;
    for _ in 0..10 {
        // A pass may surface the failure or report deferred work; what it
        // may not do is leave later guilds unvisited forever.
        let _ = execute.pass().await;
        if stale_rows_in(pool, &later).await == 0 {
            later_cleared = true;
            break;
        }
    }
    assert!(
        later_cleared,
        "later guilds must be visited despite the early guild's persistent failure"
    );
    assert_eq!(
        stale_rows_in(pool, std::slice::from_ref(&failing)).await,
        1,
        "failed work is retained for a later retry, not marked expired"
    );
    assert_eq!(fresh_rows(pool).await, 1, "fresh rows are never deleted");

    sqlx::raw_sql(
        "DROP TRIGGER aggregate_paging_refuse ON game_activity_guild_aggregates; \
         DROP FUNCTION aggregate_paging_refuse();",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut cleared = false;
    for _ in 0..10 {
        let (result, _) = execute.pass().await;
        if stale_rows_in(pool, std::slice::from_ref(&failing)).await == 0 {
            result.unwrap();
            cleared = true;
            break;
        }
    }
    assert!(
        cleared,
        "the previously failing guild expires once its failure clears"
    );
    db.close().await.unwrap();
}
