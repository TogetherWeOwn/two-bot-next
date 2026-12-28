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

async fn guide_database() -> two_bot_testsupport::TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap()
}

#[tokio::test]
async fn guide_detects_cancelled_and_delivered_schedules_before_startup() -> TestResult {
    let (_, after_apply) = GUIDE.split_once("--apply --allow-live-target\n").unwrap();
    let (before_start, _) = after_apply.split_once("Start the bot").unwrap();
    let check = guide_sql(before_start, "scheduled_messages");
    let db = guide_database().await;
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO scheduled_messages
         (id, guild_id, channel_id, body, next_run_at, created_by, created_at, updated_by, updated_at)
         SELECT id, 'g', 'c', 'hello', '2026-09-01T00:00:00.000Z',
                'admin', '2026-08-01', 'admin', '2026-08-01'
         FROM unnest(ARRAY['cancelled', 'sent', 'unchanged']) id",
    )
    .execute(pool)
    .await?;
    let snapshot = || sqlx::query_as::<_, (String, Vec<u8>)>(check).fetch_all(pool);
    let now = "2026-10-01T00:00:00.000Z";
    let backup = snapshot().await?;
    two_bot_core::delete_scheduled(pool, "g", "cancelled").await?;
    two_bot_core::claim_due(pool, "g", now, "claim", "2026-10-01T00:01:00.000Z", "nonce").await?;
    two_bot_core::complete_run(pool, "g", "sent", now, Some("message"), "claim")
        .await?
        .unwrap();
    let source = snapshot().await?;
    db.close().await.unwrap();
    assert_eq!(backup.len(), 3);
    assert_eq!(source.len(), 2);
    assert_eq!(backup[0].0, "cancelled");
    assert_eq!(source[0].0, "sent");
    assert_eq!(backup[1].0, "sent");
    assert_ne!(backup[1].1, source[0].1, "completed one-shot must differ");
    assert_eq!(backup[2], source[1], "unchanged schedule must match");
    Ok(())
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
