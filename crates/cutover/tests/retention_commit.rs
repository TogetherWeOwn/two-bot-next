//! What a purge leaves behind when its commit is slow or its alert cannot be
//! stored (#3310). No case waits for a deadline: the database clock of the runs is
//! moved instead.

use std::future::Future;
use std::time::Duration;

use sqlx::PgPool;
use tokio::io::{copy, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use two_bot_cutover::retention::{
    cancel_guild_purge, handle_guild_delete, run_retention_with_cutover, RetentionFailure,
    RetentionMode, RetentionReport, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const LATE: &str = "111111111111111111";
const ON_TIME: &str = "555555555555555555";

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP retention commit: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"));
    Some(db.await.unwrap())
}

/// A pool whose clock [`an_hour_passes`] moves, and two removed servers. One purge is
/// due in ten minutes and the other in two hours.
async fn two_purges(db: &TestDatabase) -> PgPool {
    execute(
        db.pool(),
        "CREATE SCHEMA clock;
         CREATE TABLE clock.moved AS SELECT interval '0' AS ahead;
         CREATE FUNCTION clock.clock_timestamp() RETURNS timestamptz LANGUAGE sql AS
             'SELECT pg_catalog.clock_timestamp() + ahead FROM clock.moved';
         CREATE FUNCTION clock.statement_timestamp() RETURNS timestamptz LANGUAGE sql AS
             'SELECT pg_catalog.statement_timestamp() + ahead FROM clock.moved'",
    )
    .await;
    for (guild, left) in [(LATE, "10 minutes"), (ON_TIME, "2 hours")] {
        removed(db.pool(), guild, left).await;
    }
    db.pool_with_search_path("public, clock, pg_catalog")
        .await
        .unwrap()
}

async fn an_hour_passes(db: &TestDatabase) {
    execute(db.pool(), "UPDATE clock.moved SET ahead = '1 hour'").await;
}

async fn execute(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

async fn removed(pool: &PgPool, guild: &str, left: &str) {
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, '444444444444444444')")
        .bind(guild)
        .execute(pool)
        .await
        .unwrap();
    assert!(handle_guild_delete(pool, guild, None).await.unwrap());
    sqlx::query(
        "UPDATE retention_guild_purge_queue
         SET enqueued_at = clock_timestamp() - interval '72 hours' + $2::interval
         WHERE guild_id = $1",
    )
    .bind(guild)
    .bind(left)
    .execute(pool)
    .await
    .unwrap();
}

/// One run. The bot is out of every server.
async fn run(pool: &PgPool) -> Result<RetentionReport, RetentionFailure> {
    let out = |guilds: &[String]| guilds.iter().cloned().collect();
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out).await
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn until(pool: &PgPool, what: &str, sql: &'static str) {
    for _ in 0..200 {
        if count(pool, sql).await > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

async fn alerts(pool: &PgPool) -> Vec<(i64, i64)> {
    sqlx::query_as("SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The database gets the COMMIT on time and finishes it an hour later. That makes one
/// purge late, and a third was late before. If the bot stops, nobody knows when the
/// commit ended.
async fn a_commit_that_takes_an_hour(the_bot_stops: bool) {
    let Some(db) = database().await else { return };
    let pool = two_purges(&db).await;
    removed(db.pool(), "666666666666666666", "-1 minute").await;
    execute(
        db.pool(),
        "CREATE FUNCTION clock.wait() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN PERFORM pg_advisory_xact_lock_shared(3310); RETURN NULL; END';
         CREATE CONSTRAINT TRIGGER slow_commit AFTER DELETE ON members
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION clock.wait()",
    )
    .await;
    let mut commit = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(3310)")
        .execute(&mut *commit)
        .await
        .unwrap();
    let task = tokio::spawn({
        let pool = pool.clone();
        async move { run(&pool).await }
    });
    until(
        db.pool(),
        "the commit waits",
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND query = 'COMMIT' AND wait_event_type = 'Lock'",
    )
    .await;
    an_hour_passes(&db).await;
    if the_bot_stops {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        commit.rollback().await.unwrap();
    } else {
        commit.rollback().await.unwrap();
        task.await.unwrap().unwrap();
    }
    until(
        db.pool(),
        "the purges are committed",
        "SELECT 1 - count(*) FROM (SELECT FROM members LIMIT 1) AS one",
    )
    .await;
    if the_bot_stops {
        run(&pool).await.unwrap();
    }
    let alert = if the_bot_stops { (1, 1) } else { (0, 2) };
    assert_eq!(alerts(db.pool()).await, [alert]);
    run(&pool).await.unwrap();
    assert_eq!(alerts(db.pool()).await, [alert], "no repeat");
    pool.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_purge_that_a_slow_commit_makes_late_raises_an_alert() {
    a_commit_that_takes_an_hour(false).await;
}

#[tokio::test]
async fn a_purge_that_a_slow_commit_makes_late_raises_an_alert_after_a_restart() {
    a_commit_that_takes_an_hour(true).await;
}

#[tokio::test]
async fn an_alert_that_could_not_be_stored_is_raised_later_without_the_purges_on_time() {
    let Some(db) = database().await else { return };
    let pool = two_purges(&db).await;
    removed(db.pool(), "666666666666666666", "-1 minute").await;
    execute(
        db.pool(),
        "ALTER TABLE retention_alerts RENAME TO out_of_order",
    )
    .await;
    run(&pool).await.unwrap();
    assert_eq!(count(db.pool(), "SELECT count(*) FROM members").await, 0);
    an_hour_passes(&db).await;
    execute(
        db.pool(),
        "ALTER TABLE out_of_order RENAME TO retention_alerts",
    )
    .await;
    run(&pool).await.unwrap();
    assert_eq!(alerts(db.pool()).await, [(0, 1)]);
    pool.close().await;
    db.close().await.unwrap();
}

/// Passes everything on. With a gate, the first COMMIT waits there.
async fn forward(
    client: TcpStream,
    database: TcpStream,
    mut gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
) {
    let (mut from_bot, mut to_bot) = client.into_split();
    let (mut from_database, mut to_database) = database.into_split();
    tokio::spawn(async move { copy(&mut from_database, &mut to_bot).await });
    let mut sent = vec![0; 1 << 16];
    while let Ok(length @ 1..) = from_bot.read(&mut sent).await {
        let sent = &sent[..length];
        if sent.windows(7).any(|text| text == b"COMMIT\0") {
            if let Some((held, may_go)) = gate.take() {
                held.send(()).unwrap();
                may_go.await.unwrap();
            }
        }
        if to_database.write_all(sent).await.is_err() {
            break;
        }
    }
}

/// The network keeps the COMMIT back, and the server returns in the meantime. The
/// purge can still be undone then, so the return must win. The gateway gives it 5
/// seconds. The run has lost its only connection, and still stores what it found.
#[tokio::test]
async fn a_return_wins_over_a_commit_that_has_not_arrived() {
    let Some(db) = database().await else { return };
    removed(db.pool(), ON_TIME, "71 hours").await;
    let database = db.pool().connect_options();
    let upstream = (database.get_host().to_owned(), database.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (held, commit_is_held) = oneshot::channel();
    let (let_go, may_go) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut gate = Some((held, may_go));
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let database = TcpStream::connect(upstream.clone()).await.unwrap();
            tokio::spawn(forward(client, database, gate.take()));
        }
    });
    let slow = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*database).clone().host("127.0.0.1").port(port))
        .await
        .unwrap();
    let task = tokio::spawn({
        let slow = slow.clone();
        async move { run(&slow).await }
    });
    commit_is_held.await.unwrap();
    let returned = cancel_guild_purge(db.pool(), ON_TIME, None);
    let returned = tokio::time::timeout(Duration::from_secs(5), returned).await;
    let_go.send(()).unwrap();
    let failure = task.await.unwrap().unwrap_err();
    assert_eq!(count(db.pool(), "SELECT count(*) FROM members").await, 1);
    assert!(returned.unwrap().unwrap(), "the return cancelled the purge");
    assert!(!failure.alert_unrecorded());
    db.close().await.unwrap();
}

/// The job's timeout can stop a run while raw expiry begins its transaction. The next user
/// of that connection must not write into a transaction that nobody ends.
#[tokio::test]
async fn a_run_stopped_while_a_transaction_begins_leaves_none_open() {
    let Some(db) = database().await else { return };
    let watch = db.pool();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*watch.connect_options()).clone())
        .await
        .unwrap();
    let server: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut begin = Box::pin(pool.begin());
    let begun = async || -> bool {
        sqlx::query_scalar(
            "SELECT state = 'idle in transaction' FROM pg_stat_activity WHERE pid = $1",
        )
        .bind(server)
        .fetch_one(watch)
        .await
        .unwrap()
    };
    // The server has begun, and the run has not heard of it yet.
    while !begun().await {
        let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(begin.as_mut().poll(cx)));
        if polled.await.is_ready() {
            begin = Box::pin(pool.begin());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(begin);

    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ('1', '2')")
        .execute(&pool)
        .await
        .unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(watch)
        .await
        .unwrap();
    assert_eq!(seen, 1, "the write is committed");
    sqlx::raw_sql("BEGIN; LOCK TABLE members IN SHARE ROW EXCLUSIVE MODE NOWAIT; ROLLBACK")
        .execute(watch)
        .await
        .expect("nothing holds the table");
    pool.close().await;
    db.close().await.unwrap();
}
