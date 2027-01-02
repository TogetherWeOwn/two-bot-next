//! A deadline that passes while a run is working is a missed deadline (#3310).
//!
//! Each case makes work due shortly after the run starts. The run then waits in
//! its last look at the servers, right before the commit, until that moment has
//! passed.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use two_bot_cutover::retention::{
    deletion_reviews, handle_guild_delete, request_user_deletion, run_retention_with_cutover,
    run_retention_with_membership, RetentionMode, RetentionReport, V12Cutover, Whereabouts,
};
use two_bot_testsupport::TestDatabase;

const LATE: &str = "111111111111111111";
const ON_TIME: &str = "555555555555555555";
const UNKNOWN: &str = "222222222222222222";
const MEMBER: &str = "444444444444444444";
const SOON: Duration = Duration::from_secs(5);
/// A run has this long until its commit for the 25 deletions of [`many_requests`], also on a
/// busy machine. The commit lasts until then, and the database allows it 15 seconds.
const UNTIL_THE_COMMIT_ENDS: Duration = Duration::from_secs(8);
/// Retries a timed window when a stall before the first look uses up its budget.
const START_ATTEMPTS: usize = 3;

fn retry_late(case: &str, attempt: usize) {
    eprintln!(
        "RETRY retention deadline {case} ({}/{START_ATTEMPTS}): started late",
        attempt + 1
    );
}

async fn database() -> Option<TestDatabase> {
    database_at(&sqlx::migrate!("./migrations")).await
}

async fn database_at(schema: &sqlx::migrate::Migrator) -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP retention deadline: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(TestDatabase::create(&url, schema).await.unwrap())
}

async fn member_of(pool: &PgPool, guild: &str) {
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(guild)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
}

async fn removed(pool: &PgPool, guild: &str) {
    member_of(pool, guild).await;
    assert!(handle_guild_delete(pool, guild, None).await.unwrap());
}

/// When the work is due: not before the first moment, and by the second.
type Due = (Instant, Instant);

const PURGE_DUE_IN: &str = "UPDATE retention_guild_purge_queue
     SET enqueued_at = clock_timestamp() - interval '72 hours' + make_interval(secs => $2)
     WHERE guild_id = $1";
const REQUEST_DUE_IN: &str = "UPDATE retention_deletion_requests
     SET requested_at = clock_timestamp() - interval '72 hours' + make_interval(secs => $2)
     WHERE guild_id = $1";

async fn due_in(pool: &PgPool, sql: &'static str, guild: &str, left: Duration) -> Due {
    let before = Instant::now();
    let updated = sqlx::query(sql)
        .bind(guild)
        .bind(left.as_secs_f64())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    (before + left, Instant::now() + left)
}

/// A run that starts before `due` and commits after it, or `None` if it had already
/// reached its deadline by the first look so the caller can set a fresh deadline and retry.
async fn try_run_across(pool: &PgPool, due: Due, bot_is_out: bool) -> Option<RetentionReport> {
    let looks = AtomicUsize::new(0);
    let on_time = AtomicBool::new(true);
    let look = |guilds: &[String]| -> HashSet<String> {
        if looks.fetch_add(1, Ordering::SeqCst) == 0 {
            if Instant::now() >= due.0 {
                on_time.store(false, Ordering::SeqCst);
            } else {
                // A run gives up three seconds after its last look, so most of the wait is here.
                let spare = due.0 - Duration::from_secs(2);
                std::thread::sleep(spare.saturating_duration_since(Instant::now()));
            }
        } else if on_time.load(Ordering::SeqCst) {
            std::thread::sleep(due.1.saturating_duration_since(Instant::now()));
        }
        guilds.iter().filter(|_| bot_is_out).cloned().collect()
    };
    let report =
        run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), look)
            .await
            .unwrap();
    if !on_time.into_inner() {
        return None;
    }
    assert_eq!(looks.into_inner(), 2);
    Some(report)
}

/// Member rows and queued purges that are left.
async fn left(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM members), (SELECT count(*) FROM retention_guild_purge_queue)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The counts of every alert, oldest first, and whether it can go out now.
async fn alerts(pool: &PgPool) -> Vec<(i64, i64, bool)> {
    sqlx::query_as(
        "SELECT guild_purges_unconfirmed, guild_purges_overdue, next_attempt_at <= clock_timestamp()
         FROM retention_alerts ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_purge_that_finishes_late_is_reported_and_one_on_time_is_not() {
    for attempt in 0..START_ATTEMPTS {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        removed(pool, LATE).await;
        removed(pool, ON_TIME).await;
        due_in(pool, PURGE_DUE_IN, ON_TIME, Duration::from_secs(60)).await;
        let due = due_in(pool, PURGE_DUE_IN, LATE, SOON).await;
        let Some(report) = try_run_across(pool, due, true).await else {
            retry_late("purge", attempt);
            db.close().await.unwrap();
            continue;
        };
        assert_eq!(report.guild_rows_purged, 2);
        assert_eq!(left(pool).await, (0, 0));
        assert_eq!(report.guild_purges_overdue, 1, "no later run can see it");
        assert_eq!(alerts(pool).await, [(0, 1, true)]);
        db.close().await.unwrap();
        return;
    }
    panic!("the run started on time");
}

#[tokio::test]
async fn a_held_purge_is_reported_by_the_run_in_which_its_deadline_passes() {
    const SINCE: &str = "SELECT enqueued_at::text FROM retention_guild_purge_queue";
    for attempt in 0..START_ATTEMPTS {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        removed(pool, LATE).await;
        let due = due_in(pool, PURGE_DUE_IN, LATE, SOON).await;
        let since: String = sqlx::query_scalar(SINCE).fetch_one(pool).await.unwrap();
        let Some(report) = try_run_across(pool, due, false).await else {
            retry_late("held purge", attempt);
            db.close().await.unwrap();
            continue;
        };
        assert_eq!(report.guild_purges_unconfirmed, 1);
        assert_eq!(left(pool).await, (1, 1));
        let still: String = sqlx::query_scalar(SINCE).fetch_one(pool).await.unwrap();
        assert_eq!(still, since, "the original time is kept");
        assert_eq!(report.guild_purges_overdue, 1);
        assert_eq!(alerts(pool).await, [(1, 1, true)]);
        let held = |_: &[String]| HashSet::new();
        run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), held)
            .await
            .unwrap();
        assert_eq!(alerts(pool).await, [(1, 1, true)], "no repeat");
        db.close().await.unwrap();
        return;
    }
    panic!("the run started on time");
}

/// Nothing is due while the bot is in the server. Once it may be out again, or is, the
/// deadline is the one of the removal.
#[tokio::test]
async fn a_purge_is_not_late_while_the_bot_is_known_to_be_in_the_server() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LATE).await;
    due_in(pool, PURGE_DUE_IN, LATE, Duration::ZERO).await;
    let all = |guilds: &[String]| guilds.iter().cloned().collect();
    let run = async |mode, look: fn(HashSet<String>) -> Whereabouts| {
        let look = |guilds: &[String]| look(all(guilds));
        let run = run_retention_with_membership(pool, mode, V12Cutover::default(), look);
        let report = run.await.unwrap();
        (report.guild_purges_unconfirmed, report.guild_purges_overdue)
    };
    let inside = |inside| Whereabouts {
        inside,
        ..Whereabouts::default()
    };
    assert_eq!(run(RetentionMode::DryRun, inside).await, (1, 0));
    for _ in 0..2 {
        assert_eq!(run(RetentionMode::Execute, inside).await, (1, 0));
        assert_eq!(alerts(pool).await, [(1, 0, true)], "held, and not late");
    }
    let unknown = |_| Whereabouts::default();
    assert_eq!(run(RetentionMode::DryRun, unknown).await, (1, 1));
    assert_eq!(run(RetentionMode::Execute, unknown).await, (1, 1));
    assert_eq!(alerts(pool).await, [(1, 0, true), (1, 1, true)]);
    assert_eq!(left(pool).await, (1, 1));
    let out = |out| Whereabouts {
        out,
        ..Whereabouts::default()
    };
    assert_eq!(run(RetentionMode::Execute, out).await, (0, 1));
    assert_eq!(left(pool).await, (0, 0));
    assert_eq!(alerts(pool).await.len(), 2, "no repeat");
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_member_request_that_finishes_late_is_reported_and_one_on_time_is_not() {
    for attempt in 0..START_ATTEMPTS {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        for guild in [LATE, ON_TIME] {
            member_of(pool, guild).await;
            request_user_deletion(pool, guild, MEMBER).await.unwrap();
        }
        due_in(pool, REQUEST_DUE_IN, ON_TIME, Duration::from_secs(60)).await;
        let due = due_in(pool, REQUEST_DUE_IN, LATE, SOON).await;
        let Some(report) = try_run_across(pool, due, true).await else {
            retry_late("member request", attempt);
            db.close().await.unwrap();
            continue;
        };
        assert_eq!(report.deletions_completed, 2);
        assert_eq!(left(pool).await, (0, 0));
        assert_eq!(report.deletions_overdue, 1, "no later run can see it");
        db.close().await.unwrap();
        return;
    }
    panic!("the run started on time");
}

/// 35 member requests in the order in which a run takes them, 25 at a time. Of the first 25
/// two are overdue, 22 are due in a moment and one has time. Of the last ten it is one, eight
/// and one.
async fn many_requests(pool: &PgPool, left: Duration) -> Due {
    sqlx::query("DELETE FROM retention_deletion_requests")
        .execute(pool)
        .await
        .unwrap();
    let before = Instant::now();
    sqlx::query(
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id, requested_at)
         SELECT 'many-' || to_char(n, 'FM00'),
                CASE WHEN n IN (0, 20, 34) THEN $1 WHEN n IN (1, 33) THEN $2 ELSE $3 END,
                (444444444444444400 + n)::text,
                clock_timestamp() - interval '72 hours'
                    + CASE WHEN n IN (0, 20, 34) THEN interval '-1 hour'
                           WHEN n IN (1, 33) THEN interval '1 minute'
                           ELSE make_interval(secs => $4) END
         FROM generate_series(0, 34) AS n",
    )
    .bind(UNKNOWN)
    .bind(ON_TIME)
    .bind(LATE)
    .bind(left.as_secs_f64())
    .execute(pool)
    .await
    .unwrap();
    (before + left, Instant::now() + left)
}

/// Requests by what the runs found out about their deadline, and the reviews of them.
async fn reviewed(pool: &PgPool) -> (Vec<(String, i64)>, Vec<(String, String)>) {
    let states = sqlx::query_as(
        "SELECT deadline_state, count(*) FROM retention_deletion_requests GROUP BY 1 ORDER BY 1",
    );
    let reviews = deletion_reviews(pool, None).await.unwrap();
    (states.fetch_all(pool).await.unwrap(), reviews)
}

/// However many deadlines pass while a run works or commits, it counts each of them once:
/// those of the 25 requests that it completes and those that still wait.
#[tokio::test]
async fn every_deadline_that_passes_during_a_run_is_counted() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let mut counted = Vec::new();

    let report = {
        let mut dry_report = None;
        for attempt in 0..START_ATTEMPTS {
            let due = many_requests(pool, Duration::from_secs(2)).await;
            let on_time = AtomicBool::new(true);
            let look = |guilds: &[String]| -> HashSet<String> {
                if Instant::now() >= due.0 {
                    on_time.store(false, Ordering::SeqCst);
                } else {
                    std::thread::sleep(due.1.saturating_duration_since(Instant::now()));
                }
                guilds.iter().cloned().collect()
            };
            let dry = run_retention_with_cutover(
                pool,
                RetentionMode::DryRun,
                V12Cutover::default(),
                look,
            );
            let report = dry.await.unwrap();
            if on_time.into_inner() {
                dry_report = Some(report);
                break;
            }
            retry_late("dry run", attempt);
        }
        dry_report.expect("the run started on time")
    };
    counted.push((report.deletions_completed, report.deletions_overdue));

    for in_the_commit in [false, true] {
        let report = if in_the_commit {
            commits_past_the_deadline(pool).await;
            let due = many_requests(pool, UNTIL_THE_COMMIT_ENDS).await;
            let report = run(pool).await.unwrap();
            assert!(Instant::now() > due.0);
            let in_time_by_its_own_times: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM retention_deletion_requests
                 WHERE guild_id = $1 AND completed_at < requested_at + interval '72 hours'",
            )
            .bind(LATE)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(in_time_by_its_own_times, 22, "only the commit was late");
            report
        } else {
            let mut execute_report = None;
            for attempt in 0..START_ATTEMPTS {
                let due = many_requests(pool, SOON).await;
                if let Some(report) = try_run_across(pool, due, true).await {
                    execute_report = Some(report);
                    break;
                }
                retry_late("execute run", attempt);
            }
            execute_report.expect("the run started on time")
        };
        assert!(report.pending_truncated);
        counted.push((report.deletions_completed, report.deletions_overdue));
        let (states, reviews) = reviewed(pool).await;
        let known: i64 = states.iter().map(|(_, count)| count).sum();
        assert_eq!((known, reviews.len()), (35, 33), "{states:?}");

        let next = run(pool).await.unwrap();
        counted.push((next.deletions_completed, next.deletions_overdue));
        assert_eq!(reviewed(pool).await.1, reviews, "no second review");
    }
    let (first, next) = ((25, 33), (10, 9));
    assert_eq!(counted, [first, first, next, first, next]);
    db.close().await.unwrap();
}

/// The connection is lost right after the commit, so the database cannot count. The run says
/// that at least those are late that it read before. The reviews have all of them.
#[tokio::test]
async fn a_count_that_fails_after_the_commit_hides_no_late_request() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    commits_past_the_deadline(pool).await;
    many_requests(pool, UNTIL_THE_COMMIT_ENDS).await;
    let watch = db.independent_pool().await.unwrap();
    let lost = async {
        let waits_for = async |what: &str| -> i32 {
            loop {
                let pid = sqlx::query_scalar(
                    "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                     AND state = 'active' AND pid <> pg_backend_pid() AND query LIKE $1",
                );
                if let Some(pid) = pid.bind(what).fetch_optional(&watch).await.unwrap() {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        waits_for("COMMIT").await;
        // It gets the lock with the commit, so the count waits.
        let mut held = watch.begin().await.unwrap();
        sqlx::query("SET LOCAL statement_timeout = '15s'")
            .execute(&mut *held)
            .await
            .unwrap();
        sqlx::query("LOCK TABLE retention_deletion_requests IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let counting = waits_for("SELECT count(*) FROM retention_deletion_requests%").await;
        let killed: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(counting)
            .fetch_one(&mut *held)
            .await
            .unwrap();
        assert!(killed);
        held.rollback().await.unwrap();
    };
    let lost = tokio::time::timeout(Duration::from_secs(30), lost);
    let (report, lost) = tokio::join!(run(pool), lost);
    lost.expect("the run counts after its commit");
    let report = report.unwrap();
    assert_eq!(report.deletions_completed, 25);
    assert_eq!(report.deletions_overdue, 3 + 26);
    assert_eq!(reviewed(pool).await.1.len(), 33);
    watch.close().await;
    db.close().await.unwrap();
}

/// What the runs found out about the deadline of each request, by server.
async fn judged(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT guild_id, deadline_state FROM retention_deletion_requests ORDER BY 1")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn state(guild: &str, state: &str) -> (String, Option<String>) {
    (guild.to_owned(), Some(state.to_owned()))
}

async fn hours_later(pool: &PgPool, hours: i32) {
    sqlx::query(
        "UPDATE retention_deletion_requests SET
         requested_at = requested_at - make_interval(hours => $1),
         completed_at = completed_at - make_interval(hours => $1)",
    )
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
}

async fn run(
    pool: &PgPool,
) -> Result<RetentionReport, two_bot_cutover::retention::RetentionFailure> {
    let out = |guilds: &[String]| guilds.iter().cloned().collect();
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out).await
}

/// The database takes so long over each commit that the deadlines of [`LATE`] pass in it.
async fn commits_past_the_deadline(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             PERFORM pg_sleep(extract(epoch FROM
                 NEW.requested_at + interval '72 hours 0.2 seconds' - clock_timestamp()));
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER slow_commit AFTER UPDATE OF status ON retention_deletion_requests
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.guild_id = '111111111111111111')
         EXECUTE FUNCTION slow_commit()",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// `completed_at` is from before the commit. Here the database takes so long over the
/// commit that the deadline passes, and the process may be gone by the end of it. The
/// next one starts hours later.
#[tokio::test]
async fn a_deletion_that_may_have_committed_late_is_kept_for_review() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    commits_past_the_deadline(pool).await;
    for process_dies in [false, true] {
        sqlx::query("DELETE FROM retention_deletion_requests")
            .execute(pool)
            .await
            .unwrap();
        for guild in [LATE, ON_TIME] {
            request_user_deletion(pool, guild, MEMBER).await.unwrap();
        }
        due_in(pool, REQUEST_DUE_IN, LATE, Duration::from_secs(3)).await;
        if process_dies {
            let committing = async {
                const COMMITTING: &str = "SELECT EXISTS (SELECT FROM pg_stat_activity
                     WHERE datname = current_database() AND state = 'active' AND query = 'COMMIT')";
                while !sqlx::query_scalar::<_, bool>(COMMITTING)
                    .fetch_one(pool)
                    .await
                    .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _ = run(pool) => panic!("the run ended before the commit"),
                () = committing => {}
            }
            const LANDED: &str =
                "SELECT bool_and(status = 'completed') FROM retention_deletion_requests";
            while !sqlx::query_scalar::<_, bool>(LANDED)
                .fetch_one(pool)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            hours_later(pool, 5).await;
        }
        run(pool).await.unwrap();
        let in_time_by_its_own_times: bool = sqlx::query_scalar(
            "SELECT bool_and(completed_at <= requested_at + interval '72 hours')
             FROM retention_deletion_requests",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(in_time_by_its_own_times);
        let known = [state(LATE, "unknown"), state(ON_TIME, "met")];
        assert_eq!(judged(pool).await, known, "process dies: {process_dies}");
        hours_later(pool, 100).await;
        run(pool).await.unwrap();
        assert_eq!(judged(pool).await, known, "the first answer stays");
    }
    db.close().await.unwrap();
}

/// A run that fails can still say that a request has waited for too long. The run that
/// completes it later does not take that back.
#[tokio::test]
async fn a_request_past_its_deadline_is_missed_even_if_the_run_fails() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for guild in [LATE, ON_TIME] {
        request_user_deletion(pool, guild, MEMBER).await.unwrap();
    }
    due_in(pool, REQUEST_DUE_IN, LATE, Duration::ZERO).await;
    sqlx::query("ALTER TABLE presence_probe RENAME TO missing")
        .execute(pool)
        .await
        .unwrap();
    run(pool).await.unwrap_err();
    assert_eq!(
        judged(pool).await,
        [state(LATE, "missed"), state(ON_TIME, "open")]
    );
    sqlx::query("ALTER TABLE missing RENAME TO presence_probe")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(run(pool).await.unwrap().deletions_completed, 2);
    assert_eq!(
        judged(pool).await,
        [state(LATE, "missed"), state(ON_TIME, "met")]
    );
    db.close().await.unwrap();
}

/// The Worker keeps these reviews outside the database. A restore can take a request back
/// to before its breach. The same review must come back then, not a second one.
#[tokio::test]
async fn a_missed_deadline_has_one_review_that_no_run_and_no_restore_changes() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for guild in [LATE, ON_TIME, UNKNOWN] {
        request_user_deletion(pool, guild, MEMBER).await.unwrap();
    }
    assert_eq!(deletion_reviews(pool, None).await.unwrap(), []);
    due_in(pool, REQUEST_DUE_IN, LATE, Duration::ZERO).await;
    due_in(pool, REQUEST_DUE_IN, UNKNOWN, Duration::ZERO).await;
    let backup = "UPDATE retention_deletion_requests SET deadline_state = 'open';
                  UPDATE retention_deletion_requests
                  SET status = 'completed', receipt_id = 'r', completed_at = requested_at
                  WHERE guild_id = '222222222222222222'";
    sqlx::raw_sql(backup).execute(pool).await.unwrap();
    let reviews = deletion_reviews(pool, None).await.unwrap();
    let mut states: Vec<_> = reviews.iter().map(|(_, state)| state.as_str()).collect();
    states.sort_unstable();
    assert_eq!(states, ["missed", "unknown"], "without any run");
    let rest = deletion_reviews(pool, Some(&reviews[0].0)).await.unwrap();
    assert_eq!(rest, reviews[1..], "the next page");
    assert_eq!(
        deletion_reviews(pool, Some(&reviews[1].0)).await.unwrap(),
        []
    );

    run(pool).await.unwrap();
    assert_eq!(deletion_reviews(pool, None).await.unwrap(), reviews);
    sqlx::raw_sql(backup).execute(pool).await.unwrap();
    assert_eq!(deletion_reviews(pool, None).await.unwrap(), reviews);
    db.close().await.unwrap();
}

/// Nobody looked after the commit of a request that an older build completed. One with
/// time to spare says nothing. One that was late or close to it is reviewed.
#[tokio::test]
async fn requests_from_before_the_marker_are_reviewed_only_if_late_or_close_to_it() {
    let all = sqlx::migrate!("./migrations");
    let before = sqlx::migrate::Migrator {
        migrations: all.iter().filter(|m| m.version < 513).cloned().collect(),
        ..sqlx::migrate!("./migrations")
    };
    let Some(db) = database_at(&before).await else {
        return;
    };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO retention_deletion_requests
             (request_id, guild_id, user_id, requested_at, status, completed_at, receipt_id)
         SELECT 'req-' || guild, guild, $1, now() - interval '1 year', 'completed',
                now() - interval '1 year' + took, 'rcpt-' || guild
         FROM (VALUES ('111111111111111111', interval '73 hours'),
                      ('222222222222222222', interval '71 hours 55 minutes'),
                      ('333333333333333333', interval '20 minutes')) AS old(guild, took)",
    )
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    all.run(pool).await.unwrap();
    request_user_deletion(pool, ON_TIME, MEMBER).await.unwrap();
    run(pool).await.unwrap();
    assert_eq!(
        judged(pool).await,
        [
            state(LATE, "missed"),
            state("222222222222222222", "unknown"),
            ("333333333333333333".to_owned(), None),
            state(ON_TIME, "met"),
        ]
    );
    db.close().await.unwrap();
}

/// The last DELETE waits for a cancellation that fails in the end. That wait passes
/// once. Counted twice, it would make this purge late.
#[tokio::test]
async fn a_purge_on_time_after_a_lock_wait_raises_no_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, ON_TIME).await;
    let due = due_in(pool, PURGE_DUE_IN, ON_TIME, Duration::from_secs(5)).await;
    let mut cancellation = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM retention_guild_purge_queue FOR UPDATE")
        .execute(&mut *cancellation)
        .await
        .unwrap();
    let wait = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancellation.rollback().await.unwrap();
    };
    let out = |guilds: &[String]| guilds.iter().cloned().collect();
    let run = run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out);
    let (report, ()) = tokio::join!(run, wait);
    assert!(Instant::now() < due.0, "the run ended on time");
    let report = report.unwrap();
    assert_eq!(report.guild_rows_purged, 1);
    assert_eq!(report.guild_purges_overdue, 0);
    assert_eq!(alerts(pool).await, []);
    db.close().await.unwrap();
}
