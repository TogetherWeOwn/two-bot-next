//! When a retention run raises an alert (#3310).

use std::time::Duration;

use sqlx::PgPool;
use two_bot_cutover::retention::{
    cancel_guild_purge, handle_guild_delete, request_user_deletion, run_retention,
    run_retention_with_cutover, RetentionMode, RetentionReport, V12Cutover,
};
use two_bot_cutover::retention_alerts::{begin, claim};
use two_bot_testsupport::TestDatabase;

const HELD: &str = "111111111111111111";
const LEFT: &str = "555555555555555555";
const ALSO_LEFT: &str = "666666666666666666";

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP retention alerts: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"));
    Some(db.await.unwrap())
}

/// The bot was removed from `guild`, and the purge has `left` until its deadline.
async fn removed(pool: &PgPool, guild: &str, left: &str) {
    assert!(handle_guild_delete(pool, guild, None).await.unwrap());
    due_in(pool, guild, left).await;
}

async fn due_in(pool: &PgPool, guild: &str, left: &str) {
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

/// One run. The bot may still be in [`HELD`].
async fn run(pool: &PgPool) -> RetentionReport {
    let out = |guilds: &[String]| guilds.iter().filter(|id| *id != HELD).cloned().collect();
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out)
        .await
        .unwrap()
}

/// The bodies of the alerts that this run raised.
async fn raised(pool: &PgPool) -> Vec<(i64, i64)> {
    run(pool).await;
    sqlx::query_as(
        "DELETE FROM retention_alerts RETURNING guild_purges_unconfirmed, guild_purges_overdue",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn each_new_problem_raises_one_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "71 hours").await;
    removed(pool, ALSO_LEFT, "1 minute").await;
    assert_eq!(raised(pool).await, [], "purged on time");

    removed(pool, HELD, "71 hours").await;
    assert_eq!(raised(pool).await, [(1, 0)]);
    assert_eq!(raised(pool).await, [], "no repeat");
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 1)], "purged late");
    assert_eq!(raised(pool).await, [], "no repeat");
    due_in(pool, HELD, "-1 minute").await;
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 2)]);
    assert_eq!(raised(pool).await, [], "no repeat");

    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(raised(pool).await, [], "the held purge finished, no news");
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(0, 1)]);
    removed(pool, HELD, "71 hours").await;
    assert_eq!(raised(pool).await, [(1, 0)], "a new removal is new");

    due_in(pool, HELD, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 1)]);
    assert!(cancel_guild_purge(pool, HELD, None).await.unwrap());
    removed(pool, HELD, "71 hours").await;
    assert_eq!(
        raised(pool).await,
        [(1, 0)],
        "the old breach is not counted again"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_run_that_fails_still_raises_the_alert_for_a_late_purge() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "-1 minute").await;
    sqlx::query("ALTER TABLE presence_probe RENAME TO out_of_order")
        .execute(pool)
        .await
        .unwrap();
    run_retention(pool, RetentionMode::Execute)
        .await
        .unwrap_err();
    let alerts: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(alerts, [(0, 1)]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn deletions_go_on_when_no_alert_can_be_recorded() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "-1 minute").await;
    removed(pool, HELD, "71 hours").await;
    request_user_deletion(pool, HELD, "444444444444444444")
        .await
        .unwrap();
    sqlx::query("ALTER TABLE retention_alerts RENAME TO missing")
        .execute(pool)
        .await
        .unwrap();
    let report = run(pool).await;
    assert_eq!(report.deletions_completed, 1);
    assert_eq!(report.guild_purges_unconfirmed, 1);
    assert!(report.alert_unrecorded);
    let queued: Vec<String> =
        sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(queued, [HELD]);

    sqlx::query("ALTER TABLE missing RENAME TO retention_alerts")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(raised(pool).await, [(1, 1)], "the next run raises both");
    db.close().await.unwrap();
}

/// A purge that nobody wrote down could end late, or be held, without a trace.
#[tokio::test]
async fn a_purge_waits_while_nothing_can_be_written_about_it() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const QUEUED: &str = "SELECT array_agg(enqueued_at::text ORDER BY guild_id)
                          FROM retention_guild_purge_queue";
    execute(
        pool,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''refused''; END'",
    )
    .await;
    // Refuse to say that the run asks, and then only that the purge finished.
    for (refuse, asks) in [
        ("BEFORE INSERT ON retention_purge_checks", false),
        ("BEFORE UPDATE OF finished ON retention_purge_checks", true),
    ] {
        removed(pool, HELD, "71 hours").await;
        removed(pool, LEFT, "-1 minute").await;
        request_user_deletion(pool, HELD, "444444444444444444")
            .await
            .unwrap();
        let since: Vec<String> = sqlx::query_scalar(QUEUED).fetch_one(pool).await.unwrap();
        let refuse =
            format!("CREATE TRIGGER refuse {refuse} FOR EACH STATEMENT EXECUTE FUNCTION refuse()");
        sqlx::raw_sql(sqlx::AssertSqlSafe(refuse))
            .execute(pool)
            .await
            .unwrap();
        let report = run(pool).await;
        assert_eq!(report.deletions_completed, 1);
        assert_eq!(report.guild_purges_unconfirmed, u64::from(asks));
        assert_eq!(report.guild_purges_failed, 2 - u64::from(asks));
        assert_eq!(report.guild_purges_overdue, 1);
        assert_eq!(report.alert_unrecorded, !asks);
        let still: Vec<String> = sqlx::query_scalar(QUEUED).fetch_one(pool).await.unwrap();
        assert_eq!(still, since, "the original times are kept");

        execute(pool, "DROP TRIGGER refuse ON retention_purge_checks").await;
        assert!(!run(pool).await.alert_unrecorded);
        assert_eq!(after_clean_runs(pool).await, [(1, 1)]);
    }
    db.close().await.unwrap();
}

/// The run wrote down what it asks about before this server was removed.
#[tokio::test]
async fn a_removal_during_a_run_waits_for_the_next_one() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "71 hours").await;
    execute(
        pool,
        "CREATE FUNCTION remove_another() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN INSERT INTO retention_guild_purge_queue (guild_id)
                    VALUES (''111111111111111111''); RETURN NULL; END';
         CREATE TRIGGER remove_another AFTER INSERT ON retention_purge_checks
             FOR EACH STATEMENT EXECUTE FUNCTION remove_another()",
    )
    .await;
    assert_eq!(run(pool).await.guild_purges_unconfirmed, 0);
    let queued: Vec<String> =
        sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(queued, [HELD]);
    execute(
        pool,
        "DROP TRIGGER remove_another ON retention_purge_checks",
    )
    .await;
    assert_eq!(raised(pool).await, [(1, 0)]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_alert_is_leased_to_one_delivery() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, HELD, "-1 minute").await;
    run(pool).await;
    let began = begin(pool).await.unwrap();
    let (one, other) = tokio::join!(
        claim(pool, None, began, true),
        claim(pool, None, began, false)
    );
    let bodies: Vec<String> = [one.unwrap(), other.unwrap()]
        .iter()
        .flatten()
        .map(two_bot_cutover::retention_alerts::DueAlert::body)
        .collect();
    let body = r#"{"guild_purges_unconfirmed":1,"guild_purges_overdue":1}"#;
    assert_eq!(bodies, [body]);
    db.close().await.unwrap();
}

/// What happens to [`HELD`] before the next run. Either way that run finds nothing
/// wrong. Every run starts from the database alone, as after a restart.
#[derive(Clone, Copy, Debug)]
enum Then {
    TheBotReturned,
    TheBotWasGone,
}

/// Time to the deadline, and what follows.
const CASES: [(&str, Then); 4] = [
    ("71 hours", Then::TheBotReturned),
    ("71 hours", Then::TheBotWasGone),
    ("-1 minute", Then::TheBotReturned),
    ("-1 minute", Then::TheBotWasGone),
];
/// One alert for each of [`CASES`].
const REPORTED: [&[(i64, i64)]; 4] = [&[(1, 0)], &[(1, 0)], &[(1, 1)], &[(1, 1)]];

async fn execute(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

async fn settle(pool: &PgPool, then: Then) {
    if matches!(then, Then::TheBotReturned) {
        assert!(cancel_guild_purge(pool, HELD, None).await.unwrap());
    }
}

async fn waiting(pool: &PgPool) -> Vec<(i64, i64)> {
    sqlx::query_as("SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Every alert there is after two more runs that hold nothing. Takes them away.
async fn after_clean_runs(pool: &PgPool) -> Vec<(i64, i64)> {
    for _ in 0..2 {
        run_retention(pool, RetentionMode::Execute).await.unwrap();
    }
    let queued = sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue");
    let queued: i64 = queued.fetch_one(pool).await.unwrap();
    assert_eq!(queued, 0);
    let alerts = waiting(pool).await;
    execute(pool, "DELETE FROM retention_alerts").await;
    alerts
}

#[tokio::test]
async fn an_alert_that_could_not_be_stored_outlives_its_cause() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let mut reported = Vec::new();
    for (left, then) in CASES {
        removed(pool, HELD, left).await;
        execute(pool, "ALTER TABLE retention_alerts RENAME TO missing").await;
        assert!(run(pool).await.alert_unrecorded);
        execute(pool, "ALTER TABLE missing RENAME TO retention_alerts").await;
        settle(pool, then).await;
        run_retention(pool, RetentionMode::DryRun).await.unwrap();
        assert_eq!(waiting(pool).await, [], "a dry run changes nothing");
        reported.push(after_clean_runs(pool).await);
    }
    assert_eq!(reported, REPORTED);
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_lock_on_the_queue_hides_no_alert_and_holds_up_no_run() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let mut reported = Vec::new();
    for (left, then) in CASES {
        removed(pool, HELD, left).await;
        let mut other = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM retention_guild_purge_queue")
            .execute(&mut *other)
            .await
            .unwrap();
        // A run gives up on a lock after five seconds, so a run that waits takes longer.
        let run = tokio::time::timeout(Duration::from_secs(4), run(pool)).await;
        let report = run.expect("the run does not wait");
        assert!(!report.alert_unrecorded);
        match then {
            Then::TheBotReturned => other.commit().await.unwrap(),
            Then::TheBotWasGone => other.rollback().await.unwrap(),
        }
        reported.push(after_clean_runs(pool).await);
    }
    assert_eq!(reported, REPORTED);
    db.close().await.unwrap();
}

/// The run asked, and then its connection is gone before it could commit.
#[tokio::test]
async fn a_run_that_loses_its_connection_leaves_its_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "CREATE FUNCTION lose_connection() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END'",
    )
    .await;
    let (mut at_once, mut reported) = (Vec::new(), Vec::new());
    for (left, then) in CASES {
        removed(pool, HELD, left).await;
        removed(pool, LEFT, "71 hours").await;
        execute(
            pool,
            "CREATE TRIGGER lose_connection AFTER DELETE ON members
             FOR EACH STATEMENT EXECUTE FUNCTION lose_connection()",
        )
        .await;
        let out = |guilds: &[String]| guilds.iter().filter(|id| *id != HELD).cloned().collect();
        let run =
            run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out);
        assert!(!run.await.unwrap_err().alert_unrecorded());
        at_once.push(waiting(pool).await);
        execute(pool, "DROP TRIGGER lose_connection ON members").await;
        settle(pool, then).await;
        reported.push(after_clean_runs(pool).await);
    }
    assert_eq!(reported, REPORTED);
    assert_eq!(at_once, REPORTED, "by the same run");
    db.close().await.unwrap();
}

/// The bot stops right after the run has asked, so nobody knows the answer.
#[tokio::test]
async fn a_run_that_never_ends_leaves_an_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN PERFORM pg_advisory_xact_lock_shared(3310); RETURN NULL; END';
         CREATE TRIGGER wait AFTER DELETE ON members
             FOR EACH STATEMENT EXECUTE FUNCTION wait()",
    )
    .await;
    let mut reported = Vec::new();
    for (left, then) in CASES {
        removed(pool, HELD, left).await;
        removed(pool, LEFT, "71 hours").await;
        let mut gate = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3310)")
            .execute(&mut *gate)
            .await
            .unwrap();
        let task = tokio::spawn({
            let pool = pool.clone();
            async move { run(&pool).await }
        });
        for tries in 0.. {
            assert!(tries < 200, "the run never waited");
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event = 'advisory')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waits {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        gate.rollback().await.unwrap();
        settle(pool, then).await;
        reported.push(after_clean_runs(pool).await);
    }
    // Nobody knows the answer for the other server either.
    assert_eq!(reported, [[(2, 0)], [(2, 0)], [(2, 1)], [(2, 1)]]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_alert_is_not_repeated_when_a_later_one_cannot_be_stored() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, HELD, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 1)]);
    execute(pool, "ALTER TABLE retention_alerts RENAME TO missing").await;
    run(pool).await;
    execute(pool, "ALTER TABLE missing RENAME TO retention_alerts").await;
    assert_eq!(raised(pool).await, []);
    assert_eq!(after_clean_runs(pool).await, []);
    db.close().await.unwrap();
}

/// The bot was removed from [`HELD`]. A run looked at it or not, and then nothing did
/// until it had `left` to its deadline.
async fn unseen_since(pool: &PgPool, looked: bool, left: &str) {
    removed(pool, HELD, "71 hours").await;
    if looked {
        assert_eq!(raised(pool).await, [(1, 0)]);
    }
    sqlx::query(
        "WITH queued AS (
             UPDATE retention_guild_purge_queue
             SET enqueued_at = enqueued_at - interval '71 hours' + $1::interval)
         UPDATE retention_purge_checks SET due_at = due_at - interval '71 hours' + $1::interval",
    )
    .bind(left)
    .execute(pool)
    .await
    .unwrap();
}

/// The return takes away the purge, which was all that showed the breach.
#[tokio::test]
async fn a_return_that_no_run_saw_is_late_only_after_the_deadline() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "INSERT INTO members (guild_id, member_id)
         VALUES ('111111111111111111', '444444444444444444')",
    )
    .await;
    let mut reported = Vec::new();
    for looked in [true, false] {
        for left in ["10 seconds", "-1 second"] {
            unseen_since(pool, looked, left).await;
            assert!(cancel_guild_purge(pool, HELD, None).await.unwrap());
            execute(
                pool,
                "UPDATE retention_purge_checks SET due_at = due_at - interval '1 minute'",
            )
            .await;
            reported.push(after_clean_runs(pool).await);
        }
    }
    assert_eq!(reported, [vec![], vec![(0, 1)], vec![], vec![(0, 1)]]);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);
    db.close().await.unwrap();
}

/// The write that cancels the purge also says whether that was in time. So what the runs
/// wrote down may be out of reach, or not be there.
#[tokio::test]
async fn a_return_needs_nothing_but_the_queue() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for looked in [true, false] {
        for (left, alerts) in [("10 seconds", vec![]), ("-1 second", vec![(0, 1)])] {
            for locked in [true, false] {
                unseen_since(pool, looked, left).await;
                let mut other = pool.begin().await.unwrap();
                if locked {
                    sqlx::query("LOCK TABLE retention_purge_checks")
                        .execute(&mut *other)
                        .await
                        .unwrap();
                } else {
                    execute(
                        pool,
                        "ALTER TABLE retention_purge_checks RENAME TO missing;
                         ALTER TABLE retention_guild_purge_queue RENAME removal_id TO missing",
                    )
                    .await;
                }
                // The gateway gives a return five seconds.
                let back = cancel_guild_purge(pool, HELD, None);
                let back = tokio::time::timeout(Duration::from_secs(3), back).await;
                assert!(back.expect("the return does not wait").unwrap());
                other.rollback().await.unwrap();
                if !locked {
                    execute(
                        pool,
                        "ALTER TABLE missing RENAME TO retention_purge_checks;
                         ALTER TABLE retention_guild_purge_queue RENAME missing TO removal_id",
                    )
                    .await;
                }
                let kept: Vec<String> = sqlx::query_scalar(
                    "SELECT to_jsonb(q)::text FROM retention_guild_purge_queue q",
                )
                .fetch_all(pool)
                .await
                .unwrap();
                assert!(kept.len() == 1 && !kept[0].contains(HELD), "{kept:?}");
                execute(
                    pool,
                    "UPDATE retention_purge_checks SET due_at = due_at - interval '1 minute'",
                )
                .await;
                assert_eq!(
                    after_clean_runs(pool).await,
                    alerts,
                    "{looked} {left} {locked}"
                );
            }
        }
    }
    db.close().await.unwrap();
}

/// The queue lets the purge go but takes no new row, or no word at all. Then the checks
/// take it. If they do not either, a late removal stays queued, because nothing else would
/// show the breach. The run holds it until the return can be noted. One in time goes away.
/// If a run had written it down, nobody knows later whether the return was in time.
#[tokio::test]
async fn a_return_goes_through_whatever_takes_its_word() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''refused''; END'",
    )
    .await;
    for (refused, locked) in [
        ("INSERT", false),
        ("INSERT OR UPDATE", false),
        ("INSERT OR UPDATE", true),
    ] {
        for (looked, left, reported, alerts) in [
            (true, "10 seconds", false, vec![]),
            (true, "-1 second", false, vec![(0, 1)]),
            (true, "-1 second", true, vec![]),
            (false, "10 seconds", false, vec![]),
            (false, "-1 second", false, vec![(0, 1)]),
        ] {
            unseen_since(pool, looked, left).await;
            let late = left.starts_with('-');
            let stays = locked && late;
            if reported {
                assert_eq!(raised(pool).await, [(1, 1)]);
            }
            two_bot_core::metrics::global().set_retention_alert_unrecorded(false, u64::MAX);
            let refuse = format!(
                "CREATE TRIGGER refuse BEFORE {refused} ON retention_guild_purge_queue
                 FOR EACH ROW EXECUTE FUNCTION refuse()"
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(refuse))
                .execute(pool)
                .await
                .unwrap();
            let mut other = pool.begin().await.unwrap();
            if locked {
                sqlx::query("LOCK TABLE retention_purge_checks")
                    .execute(&mut *other)
                    .await
                    .unwrap();
            }
            // The gateway gives a return five seconds.
            let back = cancel_guild_purge(pool, HELD, None);
            let back = tokio::time::timeout(Duration::from_secs(3), back).await;
            assert_eq!(back.expect("the return does not wait").unwrap(), !stays);
            assert!(!cancel_guild_purge(pool, HELD, None).await.unwrap());
            let gauge = format!("two_bot_retention_alert_unrecorded {}", u8::from(stays));
            assert!(two_bot_core::metrics::global()
                .render(None)
                .contains(&gauge));
            other.rollback().await.unwrap();
            execute(
                pool,
                "DROP TRIGGER refuse ON retention_guild_purge_queue;
                 UPDATE retention_purge_checks SET due_at = due_at - interval '1 minute'",
            )
            .await;
            if stays {
                let news = if reported { vec![] } else { vec![(1, 1)] };
                assert_eq!(raised(pool).await, news, "{looked} {left} {reported}");
                assert!(cancel_guild_purge(pool, HELD, None).await.unwrap());
            } else if reported {
                removed(pool, HELD, "71 hours").await;
                assert_eq!(raised(pool).await, [(1, 0)], "the old breach is no news");
            }
            let alerts = match (locked, looked && !late) {
                (false, _) => alerts,
                (true, true) => vec![(1, 0)],
                (true, false) => vec![],
            };
            assert_eq!(
                after_clean_runs(pool).await,
                alerts,
                "{refused} {locked} {looked} {left} {reported}"
            );
        }
    }
    db.close().await.unwrap();
}

/// Nothing takes a word, and the server came back in time. Then the bot is removed again.
/// That must not get the time of the first removal. If the database does not store that
/// the first one is over, the gateway has to hear of the return again.
#[tokio::test]
async fn a_removal_after_a_return_without_a_word_has_its_own_deadline() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''refused''; END';
         CREATE TRIGGER refuse BEFORE UPDATE ON retention_guild_purge_queue
             FOR EACH ROW EXECUTE FUNCTION refuse();
         ALTER TABLE retention_purge_checks RENAME TO missing",
    )
    .await;
    sqlx::query(
        "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
         VALUES ($1, now() - interval '71 hours 59 minutes')",
    )
    .bind(HELD)
    .execute(pool)
    .await
    .unwrap();
    execute(
        pool,
        "CREATE CONSTRAINT TRIGGER commit AFTER DELETE ON retention_guild_purge_queue
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse()",
    )
    .await;
    cancel_guild_purge(pool, HELD, None).await.unwrap_err();
    execute(pool, "DROP TRIGGER commit ON retention_guild_purge_queue").await;

    assert!(cancel_guild_purge(pool, HELD, None).await.unwrap());
    assert!(handle_guild_delete(pool, HELD, None).await.unwrap());
    let young: bool = sqlx::query_scalar(
        "SELECT enqueued_at > now() - interval '1 minute' FROM retention_guild_purge_queue",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(young, "the second removal has its own 72 hours");
    execute(
        pool,
        "DROP TRIGGER refuse ON retention_guild_purge_queue;
         ALTER TABLE missing RENAME TO retention_purge_checks",
    )
    .await;
    assert_eq!(raised(pool).await, [(1, 0)], "held, and not late");
    db.close().await.unwrap();
}

/// Wait until this many statements wait for a lock.
async fn waiting_for_a_lock(pool: &PgPool, statements: i64) {
    for tries in 0.. {
        assert!(tries < 200, "{statements} statements never waited");
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting == statements {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The run has read the queue and is about to write down the purge. The return settles
/// it first, and the run must not take that back.
#[tokio::test]
async fn a_run_that_begins_during_a_return_keeps_its_word() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    execute(
        pool,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''refused''; END';
         CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN PERFORM pg_advisory_xact_lock_shared(3310); RETURN NEW; END';
         CREATE TRIGGER wait BEFORE INSERT ON retention_purge_checks
             FOR EACH ROW WHEN (NOT NEW.finished) EXECUTE FUNCTION wait()",
    )
    .await;
    for (looked, joined, alerts) in [
        (true, "2 minutes", vec![]),
        (true, "30 seconds", vec![(0, 1)]),
        (false, "2 minutes", vec![]),
        (false, "30 seconds", vec![(0, 1)]),
    ] {
        execute(
            pool,
            "ALTER TABLE retention_purge_checks DISABLE TRIGGER wait",
        )
        .await;
        unseen_since(pool, looked, "-1 minute").await;
        execute(
            pool,
            "ALTER TABLE retention_purge_checks ENABLE TRIGGER wait",
        )
        .await;
        let joined_at = sqlx::query_scalar("SELECT clock_timestamp() - $1::interval")
            .bind(joined)
            .fetch_one(pool)
            .await
            .unwrap();
        let mut gate = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3310)")
            .execute(&mut *gate)
            .await
            .unwrap();
        let returns = async {
            waiting_for_a_lock(pool, 1).await;
            execute(
                pool,
                "CREATE TRIGGER refuse BEFORE UPDATE ON retention_guild_purge_queue
                 FOR EACH ROW EXECUTE FUNCTION refuse()",
            )
            .await;
            assert!(cancel_guild_purge(pool, HELD, joined_at).await.unwrap());
            gate.rollback().await.unwrap();
        };
        tokio::join!(run(pool), returns);
        execute(pool, "DROP TRIGGER refuse ON retention_guild_purge_queue").await;
        assert_eq!(after_clean_runs(pool).await, alerts, "{looked} {joined}");
    }
    db.close().await.unwrap();
}

/// The second run would take the question of the first one for one that nobody answered.
#[tokio::test]
async fn a_run_waits_until_the_one_before_it_has_ended() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for (left, alerts) in [("71 hours", vec![]), ("-1 minute", vec![(0, 1)])] {
        removed(pool, LEFT, left).await;
        let mut busy = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE members IN ROW EXCLUSIVE MODE")
            .execute(&mut *busy)
            .await
            .unwrap();
        let other = async {
            waiting_for_a_lock(pool, 1).await;
            let release = async {
                waiting_for_a_lock(pool, 2).await;
                busy.rollback().await.unwrap();
            };
            tokio::join!(run(pool), release);
        };
        tokio::join!(run(pool), other);
        assert_eq!(after_clean_runs(pool).await, alerts, "{left}");
    }
    db.close().await.unwrap();
}

/// Its connection dies while the row is locked. The next one can still leave the word,
/// even if the checks are out of reach.
#[tokio::test]
async fn a_late_return_that_loses_its_connection_raises_one_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    unseen_since(pool, false, "-1 second").await;
    execute(pool, "ALTER TABLE retention_purge_checks RENAME TO missing").await;
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT FROM retention_guild_purge_queue FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let kill = async {
        for tries in 0.. {
            assert!(tries < 200, "the return never waited");
            let killed: i64 = sqlx::query_scalar(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                     AND query LIKE '%retention_guild_purge_queue%'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if killed > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        held.rollback().await.unwrap();
    };
    let (back, ()) = tokio::join!(cancel_guild_purge(pool, HELD, None), kill);
    assert!(back.unwrap());
    execute(pool, "ALTER TABLE missing RENAME TO retention_purge_checks").await;
    assert_eq!(after_clean_runs(pool).await, [(0, 1)]);
    db.close().await.unwrap();
}

/// The bot hears of a return only once it is up again. Discord says when it was.
#[tokio::test]
async fn a_return_counts_from_when_the_bot_joined() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for looked in [true, false] {
        for (joined, alerts) in [
            (Some("2 minutes"), vec![]),
            (Some("30 seconds"), vec![(0, 1)]),
            // It joined before the removal, so it never left.
            (Some("80 hours"), vec![]),
            (Some("-1 hour"), vec![(0, 1)]),
            (None, vec![(0, 1)]),
        ] {
            unseen_since(pool, looked, "-1 minute").await;
            let joined_at = sqlx::query_scalar("SELECT clock_timestamp() - $1::interval")
                .bind(joined)
                .fetch_one(pool)
                .await
                .unwrap();
            assert!(cancel_guild_purge(pool, HELD, joined_at).await.unwrap());
            assert_eq!(after_clean_runs(pool).await, alerts, "{looked} {joined:?}");
        }
    }
    db.close().await.unwrap();
}

/// The run is deleting the server's rows. The late return leaves a row in the queue for
/// the same removal, and the run must not take that for the purge it did.
#[tokio::test]
async fn a_late_return_during_a_run_raises_one_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const MEMBERS: &str = "SELECT count(*) FROM members";
    execute(
        pool,
        "INSERT INTO members (guild_id, member_id)
         VALUES ('555555555555555555', '444444444444444444')",
    )
    .await;
    removed(pool, LEFT, "-1 minute").await;
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT FROM members FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let returns = async {
        for tries in 0.. {
            assert!(tries < 200, "the run never reached the server's rows");
            let parked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                     AND starts_with(query, 'DELETE FROM members'))",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if parked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cancel_guild_purge(pool, LEFT, None).await.unwrap());
        held.rollback().await.unwrap();
    };
    let (report, ()) = tokio::join!(run(pool), returns);
    assert_eq!(
        (report.guild_rows_purged, report.guild_purges_fenced),
        (0, 1)
    );
    let kept: i64 = sqlx::query_scalar(MEMBERS).fetch_one(pool).await.unwrap();
    assert_eq!(kept, 1);
    assert_eq!(waiting(pool).await, [(0, 1)], "by the same run");
    assert_eq!(after_clean_runs(pool).await, [(0, 1)], "no repeat");
    db.close().await.unwrap();
}
