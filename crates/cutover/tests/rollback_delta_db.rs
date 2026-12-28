//! Acceptance for the read-only Next-window delta report (TOG-12022).
//!
//! Seeds rows before and after `T_f` across six tables (one timestamptz,
//! two multi-column GREATEST projections, one ISO-8601 TEXT legacy column),
//! then asserts exact summary counts, unmeasurable/missing entries that are
//! reported rather than skipped, a forbidden write inside the snapshot, and
//! an NDJSON export. Real SQL, not ignored: like `mee6_import_transaction`,
//! missing/refused DB access fails rather than passing a skip.
//! Controller: python3 scripts/cargo_cache.py run -- test -p two-bot-cutover
//! --test rollback_delta_db
//! Only agent-testdb or the CI service container; never an application URL.

use two_bot_core::sticky::store::claim_sticky_post;
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import};
use two_bot_testsupport::TestDatabase;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const GUIDE: &str = include_str!("../../../docs/rollback-delta.md");

#[test]
fn guide_checks_export_size_offline_before_restore() {
    let (before_restore, _) = GUIDE
        .split_once("two-bot restore ")
        .expect("restore command");
    let check = before_restore
        .lines()
        .find_map(|line| line.trim().strip_prefix("rollback-delta import "))
        .expect("the guide must check the export offline before restore");
    assert!(before_restore.contains("8 MiB") && before_restore.contains("1 MiB"));

    let dir = std::env::temp_dir().join(format!("rollback-guide-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let run = |contents: &str| {
        std::fs::write(dir.join("rollback-rows.ndjson"), contents).unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .env_clear()
            .current_dir(&dir)
            .arg("import")
            .args(check.split_whitespace())
            .output()
            .unwrap()
    };
    let row = |size| {
        let metadata = "x".repeat(size);
        format!(r#"{{"table":"events","row":{{"metadata":"{metadata}"}}}}"#)
    };
    let part = (row(512 * 1024) + "\n").repeat(8);
    let large_file = run(&part.repeat(2));
    let valid_part = run(&part);
    let large_line = run(&row(1024 * 1024));
    std::fs::remove_dir_all(dir).unwrap();

    assert_eq!(large_file.status.code(), Some(2));
    assert!(valid_part.status.success());
    assert_eq!(large_line.status.code(), Some(2));
}

fn guide_sql(section: &'static str, relation: &str) -> &'static str {
    section
        .split("```sql")
        .skip(1)
        .filter_map(|block| block.split_once("```"))
        .flat_map(|(sql, _)| sql.split(';'))
        .find(|statement| statement.contains(relation))
        .unwrap_or_else(|| panic!("missing guide query for {relation}"))
}

async fn guide_database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap()
}

fn compare_command(
    source: &TestDatabase,
    restored: &TestDatabase,
) -> (Option<i32>, String, String) {
    let url = |db: &TestDatabase| format!("postgres://agent_test:@agent-testdb:5432/{}", db.name());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
        .env_clear()
        .arg("compare")
        .env("TWO_PREVIOUS_DATABASE_URL", url(source))
        .env("TWO_DATABASE_URL", url(restored))
        .env("TWO_DATABASE_TLS", "local-only")
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.code(),
        text(output.stdout),
        text(output.stderr),
    )
}

/// What the guide's `copy_table` does.
async fn copy_table(source: &TestDatabase, restored: &TestDatabase, table: &str) -> TestResult {
    let rows: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT jsonb_agg(to_jsonb(t)) FROM {table} t"
    )))
    .fetch_one(source.pool())
    .await?;
    let mut tx = restored.pool().begin().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("TRUNCATE {table}")))
        .execute(&mut *tx)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1)"
    )))
    .bind(rows)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Every row here can act again after a restore, and none of the later changes has a
/// new time in the column that the export looks at.
const BACKUP: &str = "
    INSERT INTO sticky_messages (guild_id, channel_id, body, created_by, created_at, updated_by, updated_at)
    VALUES ('1', '10', 'words of the sticky', '5', '2026-08-01', '5', '2026-08-01');
    INSERT INTO scheduled_messages
        (id, guild_id, channel_id, body, next_run_at, created_by, created_at, updated_by, updated_at)
    SELECT id, '1', '10', 'words of the schedule', '2026-09-01T00:00:00.000Z', '5', '2026-08-01', '5', '2026-08-01'
    FROM unnest(ARRAY['cancelled', 'sent', 'unchanged']) id;
    INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
    VALUES ('ban-done', '1', '7', '2026-09-01', 'words of the staff', 'pending', '2026-08-01'),
           ('ban-open', '1', '8', '2027-09-01', 'words of the staff', 'pending', '2026-08-01');
    INSERT INTO event_social_deliveries VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAV', 'words of the post', '2026-08-01');";

const AFTER_THE_BACKUP: &str = "
    UPDATE moderation_scheduled_unbans SET state = 'done', completed_at = '2026-10-01' WHERE request_id = 'ban-done';
    INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at)
    VALUES ('ban-new', '1', '9', 'accepted', '2026-10-01');";

const WENT_BACK: [&str; 5] = [
    "different event_social_deliveries event_key=sha256:",
    "different moderation_scheduled_unbans request_id=ban-done",
    "extra scheduled_messages id=cancelled",
    "different scheduled_messages id=sent",
    "different sticky_messages guild_id=1 channel_id=10",
];

/// The two databases after the guide's import: the rows went back, and nothing said so.
async fn source_and_restored() -> Result<(TestDatabase, TestDatabase), Box<dyn std::error::Error>> {
    let (source, restored) = (guide_database().await, guide_database().await);
    for db in [&source, &restored] {
        sqlx::raw_sql(BACKUP).execute(db.pool()).await?;
    }
    let pool = source.pool();
    let now = "2026-10-01T00:00:00.000Z";
    let claim = claim_sticky_post(pool, "1", "10", "claim", 1_790_000_000_000);
    assert!(claim.await?.is_some());
    two_bot_core::delete_scheduled(pool, "1", "cancelled").await?;
    two_bot_core::claim_due(pool, "1", now, "claim", "2026-10-01T00:01:00.000Z", "nonce").await?;
    two_bot_core::complete_run(pool, "1", "sent", now, Some("message"), "claim")
        .await?
        .unwrap();
    two_bot_cutover::event_social_store::acknowledge(pool, "01ARZ3NDEKTSV4RRFFQ69G5FAV").await?;
    sqlx::raw_sql(AFTER_THE_BACKUP).execute(pool).await?;

    let mut export = String::new();
    let mut keep = |line: String| {
        export.push_str(&(line + "\n"));
        Ok(())
    };
    export_delta(pool, "2026-09-15T00:00:00Z", &mut keep).await?;
    let imported = apply_import(restored.pool(), &parse_import(&export)?).await?;
    assert_eq!(imported.divergent, 0, "the import reports nothing");
    Ok((source, restored))
}

#[tokio::test]
async fn compare_names_every_row_that_a_restore_took_back() -> TestResult {
    let (source, restored) = source_and_restored().await?;
    let (code, lines, summary) = compare_command(&source, &restored);
    assert_eq!(code, Some(3), "{summary}");
    let found: Vec<&str> = lines.lines().collect();
    assert_eq!(found.len(), WENT_BACK.len(), "{lines}");
    for (line, expected) in found.iter().zip(WENT_BACK) {
        assert!(line.starts_with(expected), "{line}");
    }
    assert!(!format!("{lines}{summary}").contains("words"), "{lines}");

    for table in [
        "event_social_deliveries",
        "moderation_scheduled_unbans",
        "scheduled_messages",
        "sticky_messages",
    ] {
        assert_eq!(compare_command(&source, &restored).0, Some(3), "{table}");
        copy_table(&source, &restored, table).await?;
    }
    let (code, lines, summary) = compare_command(&source, &restored);
    assert_eq!((code, lines.as_str()), (Some(0), ""), "{summary}");
    source.close().await?;
    restored.close().await?;
    Ok(())
}

/// The premise that failed twice was a list of tables. Here nobody has listed them.
#[tokio::test]
async fn compare_needs_no_list_of_tables_and_sequences() -> TestResult {
    let (source, restored) = (guide_database().await, guide_database().await);
    for db in [&source, &restored] {
        sqlx::raw_sql(
            r#"CREATE TABLE "Later on" ("the key" text COLLATE "C" PRIMARY KEY, n float8);
               CREATE TABLE keyless (n int);
               CREATE SEQUENCE later_seq;
               INSERT INTO "Later on" VALUES ('b', 0.1), ('B', 0.2), ('é', 0.3), ('a"', 0.4);
               INSERT INTO keyless VALUES (1), (1), (2)"#,
        )
        .execute(db.pool())
        .await?;
    }
    assert_eq!(compare_command(&source, &restored).0, Some(0));
    sqlx::raw_sql(
        r#"UPDATE "Later on" SET n = 9 WHERE "the key" = 'B';
           DELETE FROM "Later on" WHERE "the key" = 'b';
           INSERT INTO keyless VALUES (1);
           CREATE TABLE only_here (n int);
           ALTER TABLE lfg_posts ADD COLUMN later int;
           SELECT setval('later_seq', 42)"#,
    )
    .execute(source.pool())
    .await?;
    let (code, lines, _) = compare_command(&source, &restored);
    let starts = [
        "different Later on the key=sha256:",
        "extra Later on the key=sha256:",
        "missing keyless row=",
        "other columns or another key in table lfg_posts",
        "missing table only_here",
        "behind sequence later_seq: the source is at 42",
    ];
    let found: Vec<&str> = lines.lines().collect();
    assert_eq!((code, found.len()), (Some(3), starts.len()), "{lines}");
    for (line, start) in found.iter().zip(starts) {
        assert!(line.starts_with(start), "{line}");
    }
    let elsewhere: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class WHERE relkind IN ('r', 'p', 'f', 'S')
         AND relpersistence <> 't' AND relnamespace NOT IN
             ('public'::regnamespace, 'pg_catalog'::regnamespace,
              'information_schema'::regnamespace, 'pg_toast'::regnamespace)",
    )
    .fetch_one(restored.pool())
    .await?;
    assert_eq!(elsewhere, 0, "the command looks only in public");
    source.close().await?;
    restored.close().await?;
    Ok(())
}

/// The restored database has no mark that the gateway ran on it. One that has it is named.
#[tokio::test]
async fn compare_expects_no_gateway_start_after_a_restore() -> TestResult {
    let (source, restored) = (guide_database().await, guide_database().await);
    for db in [&source, &restored] {
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS gateway_starts (
                 singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
                 started_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp())",
        )
        .execute(db.pool())
        .await?;
    }
    let start = "INSERT INTO gateway_starts (started_at) VALUES (clock_timestamp())";
    sqlx::raw_sql(start).execute(source.pool()).await?;
    let (code, lines, summary) = compare_command(&source, &restored);
    assert_eq!((code, lines.as_str()), (Some(0), ""), "{summary}");

    sqlx::raw_sql(start).execute(restored.pool()).await?;
    let (code, lines, _) = compare_command(&source, &restored);
    assert_eq!(code, Some(3), "{lines}");
    assert!(lines.starts_with("different gateway_starts "), "{lines}");

    sqlx::raw_sql("DELETE FROM gateway_starts")
        .execute(source.pool())
        .await?;
    let (code, lines, _) = compare_command(&source, &restored);
    assert_eq!(code, Some(3), "{lines}");
    assert!(lines.starts_with("extra gateway_starts "), "{lines}");
    source.close().await?;
    restored.close().await?;
    Ok(())
}

/// What a restore changes on purpose is explained, and only in that direction.
#[tokio::test]
async fn compare_accepts_only_the_safe_side_of_an_exception() -> TestResult {
    let (source, restored) = (guide_database().await, guide_database().await);
    let run = |on_source: &'static str, on_restored: &'static str| {
        let (source, restored) = (&source, &restored);
        async move {
            let undo = "TRUNCATE members, moderation_scheduled_unbans, music_member_erasure_fences,
                                 privacy_opt_out_audit, steam_member_links, gateway_onboarding_jobs CASCADE";
            for (db, sql) in [(source, on_source), (restored, on_restored)] {
                sqlx::raw_sql(undo).execute(db.pool()).await?;
                sqlx::raw_sql(sql).execute(db.pool()).await?;
            }
            Ok::<_, sqlx::Error>(compare_command(source, restored))
        }
    };
    const PROVEN: &str = "INSERT INTO members (guild_id, member_id, joined_at, stay_proven)
                          VALUES ('1', '7', '2026-08-01', TRUE)";
    const NOT_PROVEN: &str = "INSERT INTO members (guild_id, member_id, joined_at)
                              VALUES ('1', '7', '2026-08-01')";
    const OPEN: &str = "INSERT INTO moderation_scheduled_unbans
        (request_id, guild_id, user_id, execute_at, reason, state, created_at)
        VALUES ('r', '1', '7', '2026-09-01', 'x', 'pending', '2026-08-01')";
    const QUARANTINED: &str = "INSERT INTO moderation_scheduled_unbans
        (request_id, guild_id, user_id, execute_at, reason, state, created_at)
        VALUES ('r', '1', '7', '2026-09-01', 'x', 'quarantined', '2026-08-01')";
    const EARLY: &str = "INSERT INTO music_member_erasure_fences
        VALUES ('1', sha256('7'), '2026-08-01')";
    const LATE: &str = "INSERT INTO music_member_erasure_fences
        VALUES ('1', sha256('7'), '2026-08-01 00:00:00.000001')";
    const RECEIPT: &str =
        "INSERT INTO privacy_opt_out_audit (id, guild_id, member_id, actor, opted_out_at)
        VALUES (1, '1', '7', 'restore:5', '2026-08-01')";
    for (on_source, on_restored, safe) in [
        (PROVEN, NOT_PROVEN, true),
        (PROVEN, PROVEN, false),
        (NOT_PROVEN, PROVEN, false),
        (OPEN, OPEN, true),
        (OPEN, QUARANTINED, true),
        (QUARANTINED, OPEN, false),
        (EARLY, LATE, true),
        (LATE, EARLY, false),
        ("", LATE, true),
        (LATE, "", false),
        ("", RECEIPT, true),
        (RECEIPT, "", false),
    ] {
        let (code, lines, summary) = run(on_source, on_restored).await?;
        let expected = Some(if safe { 0 } else { 3 });
        assert_eq!(
            code, expected,
            "{on_source}\n{on_restored}\n{lines}{summary}"
        );
    }
    let (code, _, error) = compare_command(&source, &source);
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("same database"), "{error}");
    for db in [&source, &restored] {
        sqlx::raw_sql("ALTER TABLE events RENAME TO gone")
            .execute(db.pool())
            .await?;
    }
    let (code, _, error) = compare_command(&source, &restored);
    assert_eq!(code, Some(1), "equal, but not the bot's: {error}");
    source.close().await?;
    restored.close().await?;
    Ok(())
}

/// The bot must not start before the command has found nothing.
#[test]
fn guide_compares_every_table_right_before_startup() {
    let (before_start, _) = GUIDE.split_once("Start the bot").unwrap();
    let last_import = before_start.rfind("rollback-delta import").unwrap();
    let last_compare = before_start
        .rfind("rollback-delta compare")
        .expect("compare");
    assert!(last_compare > last_import, "nothing may change after it");
    assert!(before_start[last_compare..].contains("exit **0**"));
}

#[tokio::test]
async fn guide_reserves_event_ids_missing_from_the_export() -> TestResult {
    let (source, restored) = GUIDE.split_once("two-bot restore ").unwrap();
    let (before_import, _) = restored.split_once("rollback-delta import --file").unwrap();
    let read = guide_sql(source, "events_id_seq");
    let advance = guide_sql(before_import, "events_id_seq");
    let db = guide_database().await;
    let pool = db.pool();
    // An opt-out removed event 42. Only its journal entry survives.
    sqlx::query("SELECT setval('events_id_seq', 42)")
        .execute(pool)
        .await?;
    let mark: i64 = sqlx::query_scalar(read).fetch_one(pool).await?;
    for (restored_mark, expected) in [(41_i64, 43_i64), (50, 51)] {
        sqlx::query("SELECT setval('events_id_seq', $1)")
            .bind(restored_mark)
            .execute(pool)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(
            advance.replace("event_mark", &mark.to_string()),
        ))
        .execute(pool)
        .await?;
        let next: i64 = sqlx::query_scalar("SELECT nextval('events_id_seq')")
            .fetch_one(pool)
            .await?;
        assert_eq!(next, expected);
    }
    db.close().await.unwrap();
    Ok(())
}

#[test]
fn cli_refuses_missing_and_future_since_without_a_database() {
    for args in [
        Vec::<String>::new(),
        vec!["--since".to_owned(), "2999-01-01T00:00:00Z".to_owned()],
        vec!["--since".to_owned(), "not-a-timestamp".to_owned()],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .args(&args)
            .output()
            .expect("rollback-delta binary");
        assert_eq!(output.status.code(), Some(2), "args {args:?}");
        assert!(
            output.stdout.is_empty(),
            "usage errors carry no JSON summary"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--since"),
            "args {args:?}"
        );
    }
}
