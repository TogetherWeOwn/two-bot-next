//! A rollback must restore a member's first and third message together with the
//! events that hold them. One writer, messages in order, no late arrival.

use sqlx::PgPool;
use two_bot_core::backup::dump::dump;
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import, ApplyOutcome};
use two_bot_cutover::{record_earliest, record_event, FunnelWrite};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const MEMBER: &str = "123456789012345678";

async fn database() -> TestDatabase {
    let base_url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    let db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    // Production runs both migration chains.
    two_bot_store::migrate(db.pool()).await.unwrap();
    db
}

/// An event that happened `seconds` from now.
async fn event(pool: &PgPool, event_type: &str, seconds: i32) -> FunnelWrite {
    let occurred_at = sqlx::query_scalar(
        "SELECT to_char((now() + make_interval(secs => $1)) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .bind(seconds)
    .fetch_one(pool)
    .await
    .unwrap();
    FunnelWrite {
        member_id: Some(MEMBER.into()),
        guild_id: GUILD.into(),
        event_type: event_type.into(),
        occurred_at,
        source: "test".into(),
        metadata: None,
    }
}

async fn store(pool: &PgPool, event_type: &str, seconds: i32) {
    let event = event(pool, event_type, seconds).await;
    let db = CutoverDb::from_pool(pool.clone());
    assert!(record_event(&db, &event).await.unwrap().0, "{event_type}");
}

async fn export_since(live: &PgPool, since: &str) -> String {
    let mut file = String::new();
    export_delta(live, since, &mut |line| {
        file.push_str(&line);
        file.push('\n');
        Ok(())
    })
    .await
    .unwrap();
    file
}

async fn import(target: &PgPool, file: &str) -> ApplyOutcome {
    apply_import(target, &parse_import(file).unwrap())
        .await
        .unwrap()
}

async fn copy_since(live: &PgPool, target: &PgPool, since: &str) {
    import(target, &export_since(live, since).await).await;
}

/// The time now, with everything stored so far before it.
async fn cut(live: &PgPool) -> String {
    let cut = sqlx::query_scalar("SELECT clock_timestamp()::text")
        .fetch_one(live)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    cut
}

/// The third milestone and the member row's first and third message, as text.
async fn stored(pool: &PgPool) -> (Option<String>, Option<(Option<String>, Option<String>)>) {
    let event = sqlx::query_scalar(
        "SELECT occurred_at::text FROM events WHERE member_id = $1 AND event_type = 'third_message'",
    );
    let member = sqlx::query_as(
        "SELECT first_message_at::text, third_message_at::text FROM members WHERE member_id = $1",
    );
    (
        event.bind(MEMBER).fetch_optional(pool).await.unwrap(),
        member.bind(MEMBER).fetch_optional(pool).await.unwrap(),
    )
}

/// Restore a backup of `before`, then the messages stored after it, which were
/// sent `seconds` from now. Live and restored must agree.
async fn restore(before: &[&str], seconds: i32) {
    let (live, target) = (database().await, database().await);
    for event in before {
        store(live.pool(), event, -60).await;
    }
    copy_since(live.pool(), target.pool(), "1970-01-01T00:00:00Z").await;
    let cut = cut(live.pool()).await;
    for (n, event) in ["first_message", "second_message", "third_message"]
        .into_iter()
        .enumerate()
    {
        store(live.pool(), event, seconds + n as i32).await;
    }
    copy_since(live.pool(), target.pool(), &cut).await;

    let (live_side, restored) = (stored(live.pool()).await, stored(target.pool()).await);
    live.close().await.unwrap();
    target.close().await.unwrap();
    assert!(live_side.0.is_some());
    assert_eq!(restored.0, live_side.0, "the event");
    assert_eq!(restored.1, live_side.1, "the member row");
}

/// The backup has the member's row, from the join.
#[tokio::test]
async fn a_member_in_the_backup_gets_the_restored_milestones() {
    restore(&["member_join"], 1).await;
}

/// Sent before the backup and stored after it, as when a session resumes.
#[tokio::test]
async fn a_member_stored_after_the_backup_is_restored() {
    restore(&[], -30).await;
}

/// All events, and all members without the times that no event restores.
async fn everything(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "(SELECT to_jsonb(e)::text FROM events AS e ORDER BY id)
         UNION ALL SELECT (to_jsonb(m) - 'last_active_at')::text FROM members AS m",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The voice visit is the third time that a member row repeats.
#[tokio::test]
async fn a_first_voice_visit_is_restored_and_a_second_import_changes_nothing() {
    let (live, target) = (database().await, database().await);
    store(live.pool(), "member_join", -60).await;
    copy_since(live.pool(), target.pool(), "1970-01-01T00:00:00Z").await;
    let cut = cut(live.pool()).await;
    store(live.pool(), "first_message", -30).await;
    store(live.pool(), "first_voice_session", -20).await;
    let file = export_since(live.pool(), &cut).await;
    for inserted in [2, 0] {
        let outcome = import(target.pool(), &file).await;
        assert_eq!((outcome.inserted, outcome.moved), (inserted, 0));
        assert_eq!(
            everything(target.pool()).await,
            everything(live.pool()).await
        );
    }
    live.close().await.unwrap();
    target.close().await.unwrap();
}

/// A backfill moves milestones that an earlier import already brought. The next
/// file moves them too, and the first file cannot undo that.
#[tokio::test]
async fn a_backfilled_time_reaches_a_row_that_is_already_there() {
    let (live, target) = (database().await, database().await);
    let cut = cut(live.pool()).await;
    let kinds = ["first_message", "third_message", "first_voice_session"];
    for kind in kinds {
        store(live.pool(), kind, -30).await;
    }
    let first = export_since(live.pool(), &cut).await;
    import(target.pool(), &first).await;
    for kind in kinds {
        let earlier = event(live.pool(), kind, -90).await;
        let db = CutoverDb::from_pool(live.pool().clone());
        assert!(!record_earliest(&db, &earlier).await.unwrap().0, "{kind}");
    }
    let second = export_since(live.pool(), &cut).await;
    for (file, moved) in [(&second, 3), (&second, 0), (&first, 0)] {
        assert_eq!(import(target.pool(), file).await.moved, moved);
        assert_eq!(
            everything(target.pool()).await,
            everything(live.pool()).await
        );
    }
    live.close().await.unwrap();
    target.close().await.unwrap();
}

/// A row that was deleted and written again is another row. It stays as it is,
/// and the import reports it, also if its time is earlier.
#[tokio::test]
async fn another_row_under_the_same_key_is_reported_and_kept() {
    let (live, target) = (database().await, database().await);
    store(live.pool(), "first_message", -30).await;
    copy_since(live.pool(), target.pool(), "1970-01-01T00:00:00Z").await;
    let (before, cut) = (everything(target.pool()).await, cut(live.pool()).await);
    sqlx::raw_sql("DELETE FROM events; DELETE FROM members")
        .execute(live.pool())
        .await
        .unwrap();
    store(live.pool(), "first_message", -90).await;
    let outcome = import(target.pool(), &export_since(live.pool(), &cut).await).await;
    assert_eq!((outcome.inserted, outcome.moved), (0, 0));
    assert_eq!(outcome.divergent, 2, "{:?}", outcome.divergent_keys);
    assert_eq!(everything(target.pool()).await, before);
    live.close().await.unwrap();
    target.close().await.unwrap();
}

/// The report has 30 seconds. Members once took a search of the whole event list
/// each if PostgreSQL expected that list not to fit in memory. The statistics
/// decide that, so there must be some. The count against a backup file has the
/// same 30 seconds. That file has only the first members, because the bot refuses
/// a backup above 256 MB.
#[tokio::test]
async fn a_large_report_finishes_and_the_export_limit_stays() {
    let base_url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    for (members, events) in [(20_000, 160_000), (150_000, 150_000)] {
        let live = database().await;
        let (server, _) = base_url.rsplit_once('/').unwrap();
        let url = format!("{server}/{}", live.name());
        // The fixture's own pool stops a statement after 5 seconds.
        let seed = PgPool::connect(&url).await.unwrap();
        let run_sql = |sql: String| sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&seed);
        // Every member has an old event. Member 0 also has a new time of its own.
        let join = |from: i64, to: i64| {
            format!(
                "INSERT INTO members (guild_id, member_id, joined_at, last_active_at)
                 SELECT '{GUILD}', ({MEMBER} + n)::text, '2026-01-01', CASE WHEN n = 0 THEN '2026-02-02'::timestamptz END
                 FROM generate_series({from}, {to}) AS n;
                 INSERT INTO events (guild_id, member_id, event_type, occurred_at, source, idempotency_key, recorded_at)
                 SELECT '{GUILD}', ({MEMBER} + n)::text, 'member_join', '2026-01-01', 'test', 'join:' || n, '2026-01-01'
                 FROM generate_series({from}, {to}) AS n;"
            )
        };
        run_sql(join(0, 10_000)).await.unwrap();
        let backup = std::env::temp_dir().join(format!("{}.dump", live.name()));
        dump(&seed, &backup).await.unwrap();
        run_sql(join(10_001, members + 100)).await.unwrap();
        // The new events are of the members from 1 on, without the last 100.
        run_sql(format!(
            "INSERT INTO events (guild_id, member_id, event_type, occurred_at, source, idempotency_key, recorded_at)
             SELECT '{GUILD}', ({MEMBER} + 1 + n * {members}::bigint / {events})::text, 'voice_session_start',
                    '2026-01-15', 'test', 'voice:' || n, '2026-02-02'
             FROM generate_series(0, {events} - 1) AS n;
             ANALYZE members, events"
        ))
        .await
        .unwrap();
        seed.close().await;
        let run = |args: &[&str]| {
            std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
                .env_clear()
                .env("TWO_DATABASE_URL", &url)
                .env("TWO_DATABASE_TLS", "local-only")
                .args(["--since", "2026-02-01T00:00:00Z"])
                .args(args)
                .output()
                .unwrap()
        };
        for with in [&[][..], &["--backup", backup.to_str().unwrap()]] {
            let case = format!("{members} {with:?}");
            let output = run(with);
            let errors = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(0), "{case}: {errors}");
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let count = |table: &str| {
                let tables = report["tables"].as_array().unwrap();
                let entry = tables.iter().find(|entry| entry["table"] == table);
                entry.unwrap()["count"].as_i64().unwrap()
            };
            // The file lacks every join after it, whatever its stored time.
            let (joins, idle) = if with.is_empty() {
                (0, 0)
            } else {
                (members + 100 - 10_000, 100)
            };
            assert_eq!(count("events"), events + joins, "{case}");
            assert_eq!(count("members"), members + 1 + idle, "{case}");

            // The export still refuses more than 50,000 rows of a table.
            let output = run(&[with, &["--export", "/dev/null"]].concat());
            let errors = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{case}: {errors}");
            assert!(errors.contains("events"), "{case}: {errors}");
        }
        std::fs::remove_file(backup).unwrap();
        live.close().await.unwrap();
    }
}
