//! A server that returns before its purge commits keeps its data (#3310).
//!
//! A row lock parks the Execute pass at a chosen stage. Rejoins then run through
//! a pool whose statement timeout is far shorter than the time the pass stays
//! parked, as when a real pass outlasts the 15 second production timeout.
//!
//! Fixed fake snowflakes and disposable databases only.

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::task::{JoinHandle, JoinSet};
use two_bot_cutover::retention::{
    cancel_guild_purge, handle_guild_delete, run_retention, RetentionFailure, RetentionMode,
    RetentionReport,
};
use two_bot_testsupport::TestDatabase;

const LIVE_GUILD: &str = "111111111111111111";
const MEMBER: &str = "444444444444444444";
const REJOIN_TIMEOUT: &str = "250ms";
const REJOIN_ATTEMPTS: usize = 4;
const BATCH: u64 = 24;
const ROWS_PER_GUILD: u64 = 3;
const SEED: u64 = 3310;

type Pass = JoinHandle<Result<RetentionReport, RetentionFailure>>;

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the retention database suite"
            );
            eprintln!("SKIP retention rejoin: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

/// Seed `BATCH` removed servers and queue them in order.
async fn queue_batch(pool: &PgPool) -> Vec<String> {
    let guilds: Vec<String> = (0..BATCH)
        .map(|n| (300_000_000_000_000_000 + n).to_string())
        .collect();
    for guild in &guilds {
        for sql in [
            "INSERT INTO members (guild_id, member_id) VALUES ($1, $2)",
            "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
             VALUES ($1, $2, 150, 150, now())",
            "INSERT INTO member_ranks (guild_id, member_id, updated_at) VALUES ($1, $2, now())",
        ] {
            sqlx::query(sql)
                .bind(guild)
                .bind(MEMBER)
                .execute(pool)
                .await
                .unwrap();
        }
        assert!(handle_guild_delete(pool, guild, None).await.unwrap());
    }
    guilds
}

async fn rows(pool: &PgPool, guild: &str) -> u64 {
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM members WHERE guild_id = $1)
              + (SELECT count(*) FROM member_levels WHERE guild_id = $1)
              + (SELECT count(*) FROM member_ranks WHERE guild_id = $1)",
    )
    .bind(guild)
    .fetch_one(pool)
    .await
    .unwrap();
    rows as u64
}

async fn queued(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue ORDER BY guild_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Lock one row so the pass stops when it reaches it.
async fn hold(pool: &PgPool, sql: &'static str, guild: &str) -> Transaction<'static, Postgres> {
    let mut held = pool.begin().await.unwrap();
    let locked = sqlx::query(sql)
        .bind(guild)
        .fetch_all(&mut *held)
        .await
        .unwrap();
    assert_eq!(locked.len(), 1, "the hold needs its row");
    held
}

/// Hold the pass before it purges any server.
async fn hold_before_purges(pool: &PgPool) -> Transaction<'static, Postgres> {
    sqlx::query(
        "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
         VALUES ($1, to_char(now() - interval '40 days', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 12)",
    )
    .bind(LIVE_GUILD)
    .execute(pool)
    .await
    .unwrap();
    hold(
        pool,
        "SELECT guild_id FROM presence_probe WHERE guild_id = $1 FOR UPDATE",
        LIVE_GUILD,
    )
    .await
}

/// Hold the pass inside its last purge, after it deleted every other server.
async fn hold_in_last_purge(pool: &PgPool, guilds: &[String]) -> Transaction<'static, Postgres> {
    hold(
        pool,
        "SELECT guild_id FROM members WHERE guild_id = $1 FOR UPDATE",
        guilds.last().unwrap(),
    )
    .await
}

fn start_pass(pool: &PgPool) -> Pass {
    let pool = pool.clone();
    tokio::spawn(async move { run_retention(&pool, RetentionMode::Execute).await })
}

/// Wait until the pass is parked on the held row and return its backend.
async fn parked(pool: &PgPool, statement: &str) -> i32 {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND starts_with(query, $1)",
            )
            .bind(statement)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = pid {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the pass must reach the held row")
}

/// A new pool whose statements give up long before the held pass moves on.
async fn impatient_pool(db: &TestDatabase) -> PgPool {
    PgPoolOptions::new()
        .max_connections(REJOIN_ATTEMPTS as u32)
        .connect_with(
            db.pool()
                .connect_options()
                .as_ref()
                .clone()
                .options([("statement_timeout", REJOIN_TIMEOUT)]),
        )
        .await
        .unwrap()
}

/// Deliver the rejoin several times at once on a new pool, then close the pool
/// as a bot restart would. Timed out attempts are expected to fail.
async fn rejoin_then_restart(db: &TestDatabase, guild: &str) {
    let pool = impatient_pool(db).await;
    let mut attempts = JoinSet::new();
    for _ in 0..REJOIN_ATTEMPTS {
        let (pool, guild) = (pool.clone(), guild.to_owned());
        attempts.spawn(async move { cancel_guild_purge(&pool, &guild, None).await });
    }
    let results = attempts.join_all().await;
    let timed_out = results.iter().filter(|result| result.is_err()).count();
    eprintln!("rejoin {guild}: {timed_out} of {REJOIN_ATTEMPTS} attempts timed out");
    pool.close().await;
}

#[tokio::test]
async fn a_rejoin_that_outlasts_its_timeout_before_the_purge_keeps_its_data() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let returning = &guilds[BATCH as usize / 2];
    let held = hold_before_purges(pool).await;
    let pass = start_pass(pool);
    parked(pool, "DELETE FROM presence_probe").await;

    rejoin_then_restart(&db, returning).await;
    rejoin_then_restart(&db, returning).await;
    held.rollback().await.unwrap();
    let report = pass.await.unwrap().unwrap();

    assert_eq!(rows(pool, returning).await, ROWS_PER_GUILD);
    assert_eq!(
        report.guild_rows_purged,
        (BATCH - 1) * ROWS_PER_GUILD,
        "every server that stayed away is purged in the same pass"
    );
    assert_eq!(queued(pool).await, Vec::<String>::new());
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_rejoin_after_its_rows_were_deleted_but_not_committed_keeps_its_data() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let returning = [&guilds[0], &guilds[BATCH as usize / 2]];
    let held = hold_in_last_purge(pool, &guilds).await;
    let pass = start_pass(pool);
    parked(pool, "DELETE FROM members").await;

    for guild in returning {
        rejoin_then_restart(&db, guild).await;
    }
    held.rollback().await.unwrap();
    let report = pass.await.unwrap().unwrap();

    for guild in returning {
        assert_eq!(rows(pool, guild).await, ROWS_PER_GUILD, "server {guild}");
    }
    assert_eq!(
        report.guild_rows_purged,
        (BATCH - 2) * ROWS_PER_GUILD,
        "every server that stayed away is purged in the same pass"
    );
    assert_eq!(queued(pool).await, Vec::<String>::new());
    db.close().await.unwrap();
}

/// The second removal is a new purge request. It must not let the running pass
/// finish the purge that the rejoin cancelled.
#[tokio::test]
async fn a_server_removed_again_during_the_pass_waits_for_the_next_pass() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let returning = &guilds[0];
    let held = hold_in_last_purge(pool, &guilds).await;
    let pass = start_pass(pool);
    parked(pool, "DELETE FROM members").await;

    rejoin_then_restart(&db, returning).await;
    let impatient = impatient_pool(&db).await;
    let removed_again = handle_guild_delete(&impatient, returning, None).await;
    eprintln!("second removal recorded: {}", removed_again.is_ok());
    impatient.close().await;
    held.rollback().await.unwrap();
    pass.await.unwrap().unwrap();
    assert_eq!(rows(pool, returning).await, ROWS_PER_GUILD);
    assert_eq!(queued(pool).await, [returning.as_str()]);

    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(report.guild_rows_purged, ROWS_PER_GUILD);
    assert_eq!(queued(pool).await, Vec::<String>::new());
    db.close().await.unwrap();
}

/// Another server in the same pass left at the exact time of the second removal.
#[tokio::test]
async fn a_second_removal_at_another_listed_servers_time_waits_for_the_next_pass() {
    second_removal_at_the_time_of(1).await;
}

/// The clock went back to the time of the first removal.
#[tokio::test]
async fn a_second_removal_at_its_own_earlier_time_waits_for_the_next_pass() {
    second_removal_at_the_time_of(0).await;
}

async fn second_removal_at_the_time_of(listed: usize) {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let returning = &guilds[0];
    let time: String = sqlx::query_scalar(
        "SELECT enqueued_at::text FROM retention_guild_purge_queue WHERE guild_id = $1",
    )
    .bind(&guilds[listed])
    .fetch_one(pool)
    .await
    .unwrap();
    let held = hold_in_last_purge(pool, &guilds).await;
    let pass = start_pass(pool);
    parked(pool, "DELETE FROM members").await;

    assert!(cancel_guild_purge(pool, returning, None).await.unwrap());
    sqlx::query(
        "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
         VALUES ($1, $2::timestamptz)",
    )
    .bind(returning)
    .bind(&time)
    .execute(pool)
    .await
    .unwrap();
    held.rollback().await.unwrap();
    let report = pass.await.unwrap().unwrap();

    assert_eq!(rows(pool, returning).await, ROWS_PER_GUILD);
    assert_eq!(queued(pool).await, [returning.as_str()]);
    assert_eq!(report.guild_rows_purged, (BATCH - 1) * ROWS_PER_GUILD);
    db.close().await.unwrap();
}

/// The next pass can start before the gateway replays a failed rejoin.
#[tokio::test]
async fn a_rejoin_survives_a_pass_that_dies_and_restarts() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let returning = &guilds[0];
    let held = hold_in_last_purge(pool, &guilds).await;
    let pass = start_pass(pool);
    let pid = parked(pool, "DELETE FROM members").await;

    rejoin_then_restart(&db, returning).await;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT pg_terminate_backend($1, 4000)")
            .bind(pid)
            .fetch_one(pool)
            .await
            .unwrap()
    );
    held.rollback().await.unwrap();
    assert!(pass.await.unwrap().is_err(), "the pass lost its connection");
    for guild in &guilds {
        assert_eq!(rows(pool, guild).await, ROWS_PER_GUILD, "server {guild}");
    }

    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(rows(pool, returning).await, ROWS_PER_GUILD);
    assert_eq!(report.guild_rows_purged, (BATCH - 1) * ROWS_PER_GUILD);
    assert_eq!(queued(pool).await, Vec::<String>::new());
    db.close().await.unwrap();
}

/// Each rejoin races the pass at a seeded delay. Whichever wins, the answer a
/// rejoin gets must match what happened to all of that server's rows.
#[tokio::test]
async fn racing_rejoins_keep_everything_or_nothing() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let mut state = SEED;
    let mut races = JoinSet::new();
    let pass = start_pass(pool);
    for guild in guilds.iter().step_by(2).cloned() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let delay = Duration::from_millis((state >> 33) % 400);
        let pool = pool.clone();
        races.spawn(async move {
            tokio::time::sleep(delay).await;
            let kept = cancel_guild_purge(&pool, &guild, None).await.unwrap();
            (guild, kept)
        });
    }
    let races = races.join_all().await;
    let report = pass.await.unwrap().unwrap();

    let mut kept_guilds = 0;
    for (guild, kept) in races {
        kept_guilds += u64::from(kept);
        let expected = if kept { ROWS_PER_GUILD } else { 0 };
        assert_eq!(rows(pool, &guild).await, expected, "server {guild}");
    }
    for guild in guilds.iter().skip(1).step_by(2) {
        assert_eq!(rows(pool, guild).await, 0, "server {guild} never returned");
    }
    assert_eq!(
        report.guild_rows_purged,
        (BATCH - kept_guilds) * ROWS_PER_GUILD
    );
    assert_eq!(queued(pool).await, Vec::<String>::new());
    db.close().await.unwrap();
}

/// Negative control. A purge that already committed cannot be undone.
#[tokio::test]
async fn a_rejoin_after_the_purge_committed_cancels_nothing() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let guilds = queue_batch(pool).await;
    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(report.guild_rows_purged, BATCH * ROWS_PER_GUILD);
    assert!(!cancel_guild_purge(pool, &guilds[0], None).await.unwrap());
    assert_eq!(rows(pool, &guilds[0]).await, 0);
    db.close().await.unwrap();
}
