use std::process::{Command, Output};

use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use twilight_model::id::{marker::MessageMarker, Id};
use two_bot_cutover::{
    backfill_metadata::{HistoricalMessage, HistoryChannel, HistoryError},
    backfill_metadata_restore::{rehearse_and_apply, restore, PageChange, PageReceipt},
    date_to_snowflake,
    privacy::{opt_back_in, opt_out_member},
    staging_migrate::MIGRATOR,
    CutoverDb,
};
use two_bot_testsupport::TestDatabase;

fn message(at: OffsetDateTime, sequence: u64, author: Option<u64>) -> HistoricalMessage {
    let millis = (at.unix_timestamp_nanos() / 1_000_000).try_into().unwrap();
    let id = date_to_snowflake(millis).parse::<u64>().unwrap() + sequence;
    HistoricalMessage {
        id: Id::new(id),
        author: author.map(Id::new),
    }
}

fn run_recovery(live: &str, copy: &str, receipt: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_backfill-metadata"));
    command
        .env_clear()
        .env("TWO_DATABASE_URL", live)
        .env("TWO_DATABASE_TLS", "local-only")
        .env("TWO_ANALYTICS_BACKFILL_ENABLED", "1")
        .env("STATBOT_COPY_DATABASE_URL", copy)
        .args([
            "--protected-history=recovery-preflight",
            "--guild=10000000000000010",
            "--channel=20",
            "--max-rows=2",
            "--restore-receipt",
            receipt,
        ]);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command.output().unwrap()
}

async fn history_state(pool: &PgPool) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(c) ORDER BY family) FROM backfill_cursors c),
            (SELECT jsonb_agg(to_jsonb(e) ORDER BY dedup_key) FROM event_store e),
            (SELECT jsonb_agg(to_jsonb(d) ORDER BY guild_id, channel_id, day)
             FROM backfill_metadata_daily_counts d))",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn assert_recovery(output: Output, expected: &str) {
    let diagnostic = format!("{expected}\n");
    if expected == "investigate" {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, diagnostic.as_bytes());
    } else {
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, diagnostic.as_bytes());
        assert!(output.stderr.is_empty());
    }
}

#[tokio::test]
async fn pending_receipt_preflight_classifies_without_persisting_the_inverse() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
    let copy = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let (authority, _) = url.rsplit_once('/').unwrap();
    let fixture_url = |db: &TestDatabase| {
        let url = format!(
            "{authority}/{}",
            db.pool().connect_options().get_database().unwrap()
        );
        two_bot_testsupport::guard_database_url(&url).unwrap();
        url
    };
    let copy_url = fixture_url(&copy);
    let scope = HistoryChannel {
        guild: Id::new(10_000_000_000_000_010),
        channel: Id::new(20),
    };
    let now = OffsetDateTime::now_utc();
    let page = [
        message(now - Duration::days(1), 0, Some(40)),
        message(now - Duration::days(31), 0, Some(41)),
    ];
    let baseline = history_state(copy.pool()).await;
    for (commits, superseded, expected) in [
        (true, false, "exact-match"),
        (false, false, "unchanged-baseline"),
        (true, true, "investigate"),
    ] {
        let live = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
        let live_url = fixture_url(&live);
        let mut pending = None;
        let applied = rehearse_and_apply(live.pool(), copy.pool(), scope, None, &page, |r| {
            assert_eq!((r.change.raw, r.change.days), (1, 1));
            let at = r.at.format(&Rfc3339).unwrap();
            pending = Some((at, r.baseline.clone()));
            if commits {
                Ok(())
            } else {
                Err(HistoryError::Invalid)
            }
        })
        .await;
        assert_eq!(applied.is_ok(), commits);
        let (at, hash) = pending.unwrap();
        let receipt = format!("{at} {hash} 1 1");
        if superseded {
            let next = message(now - Duration::days(32), 0, Some(42));
            scope
                .record_page(live.pool(), Some(page[1].id), &[next])
                .await
                .unwrap();
        }
        let before = history_state(live.pool()).await;
        assert_recovery(run_recovery(&live_url, &copy_url, &receipt), expected);
        assert_eq!(history_state(live.pool()).await, before);
        if expected == "exact-match" {
            for wrong in [
                format!("{at} {} 1 1", "f".repeat(64)),
                format!("{at} {hash} 2 1"),
            ] {
                assert_recovery(run_recovery(&live_url, &copy_url, &wrong), "investigate");
                assert_eq!(history_state(live.pool()).await, before);
            }
            // A different day can diverge even when the inverse removes
            // exactly the counts in the receipt.
            sqlx::query(
                "INSERT INTO backfill_metadata_daily_counts VALUES ($1, '20', $2, 1, now())",
            )
            .bind(scope.guild.to_string())
            .bind((now - Duration::days(33)).date())
            .execute(live.pool())
            .await
            .unwrap();
            let diverged = history_state(live.pool()).await;
            assert_recovery(run_recovery(&live_url, &copy_url, &receipt), "investigate");
            assert_eq!(history_state(live.pool()).await, diverged);

            // A baseline cursor and daily image alone cannot rule out remnants.
            sqlx::raw_sql(
                "DELETE FROM backfill_cursors; DELETE FROM backfill_metadata_daily_counts",
            )
            .execute(live.pool())
            .await
            .unwrap();
            let remnants = history_state(live.pool()).await;
            assert_recovery(run_recovery(&live_url, &copy_url, &receipt), "investigate");
            assert_eq!(history_state(live.pool()).await, remnants);
        }
        live.close().await.unwrap();
    }
    assert_eq!(history_state(copy.pool()).await, baseline);
    copy.close().await.unwrap();
}

#[tokio::test]
async fn protected_page_rehearses_and_restores_only_its_changes() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
    let live = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let copy = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let scope = HistoryChannel {
        guild: Id::new(10),
        channel: Id::new(20),
    };
    let unrelated = HistoryChannel {
        guild: scope.guild,
        channel: Id::new(21),
    };
    let now = OffsetDateTime::now_utc();
    let rows = [
        message(now - Duration::days(1), 0, Some(40)),
        message(now - Duration::days(31), 0, Some(41)),
    ];
    let before = message(now - Duration::minutes(1), 0, None).id;
    for db in [&live, &copy] {
        sqlx::query("ALTER TABLE event_store ALTER received_at SET DEFAULT 'epoch'")
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO backfill_cursors VALUES ('history-metadata:10:20', $1, $2)")
            .bind(before.to_string())
            .bind(now)
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO backfill_metadata_daily_counts VALUES ('10', '20', $1, 10, $2)")
            .bind((now - Duration::days(31)).date())
            .bind(now)
            .execute(db.pool())
            .await
            .unwrap();
    }
    let other = unrelated
        .record_page(live.pool(), None, &rows)
        .await
        .unwrap();
    let receipt = rehearse_and_apply(live.pool(), copy.pool(), scope, Some(before), &rows, |_| {
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!((receipt.change.raw, receipt.change.days), (1, 1));
    assert_eq!(scope.cursor(live.pool()).await.unwrap(), Some(rows[1].id));
    assert_eq!(scope.cursor(copy.pool()).await.unwrap(), Some(before));
    assert!(matches!(
        rehearse_and_apply(
            live.pool(),
            copy.pool(),
            scope,
            Some(before),
            &rows,
            |_| Ok(())
        )
        .await,
        Err(HistoryError::Concurrent)
    ));
    let wrong_backup = PageReceipt {
        baseline: String::new(),
        ..receipt
    };
    assert!(matches!(
        restore(live.pool(), copy.pool(), scope, &wrong_backup).await,
        Err(HistoryError::Invalid)
    ));
    let wrong_count = PageReceipt {
        baseline: receipt.baseline.clone(),
        change: PageChange {
            raw: 0,
            ..receipt.change
        },
        ..receipt
    };
    assert!(matches!(
        restore(live.pool(), copy.pool(), scope, &wrong_count).await,
        Err(HistoryError::Concurrent)
    ));
    assert_eq!(scope.cursor(live.pool()).await.unwrap(), Some(rows[1].id));
    restore(live.pool(), copy.pool(), scope, &receipt)
        .await
        .unwrap();
    assert_eq!(scope.cursor(live.pool()).await.unwrap(), Some(before));
    assert_eq!(unrelated.cursor(live.pool()).await.unwrap(), Some(other));
    let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store WHERE channel_id = '20'")
        .fetch_one(live.pool())
        .await
        .unwrap();
    assert_eq!(raw, 0);
    let day: i64 = sqlx::query_scalar(
        "SELECT message_count FROM backfill_metadata_daily_counts WHERE channel_id = '20'",
    )
    .fetch_one(live.pool())
    .await
    .unwrap();
    assert_eq!(day, 10);
    assert!(matches!(
        restore(live.pool(), copy.pool(), scope, &receipt).await,
        Err(HistoryError::Concurrent)
    ));
    let first = HistoryChannel {
        guild: Id::new(10_000_000_000_000_010),
        channel: Id::new(10_000_000_000_000_022),
    };
    assert!(matches!(
        rehearse_and_apply(live.pool(), copy.pool(), first, None, &rows, |_| {
            Err(HistoryError::Invalid)
        })
        .await,
        Err(HistoryError::Invalid)
    ));
    assert_eq!(first.cursor(live.pool()).await.unwrap(), None);
    let receipt = rehearse_and_apply(live.pool(), copy.pool(), first, None, &rows, |_| Ok(()))
        .await
        .unwrap();
    let (authority, _) = url.rsplit_once('/').unwrap();
    let fixture_url = |db: &TestDatabase| {
        let options = db.pool().connect_options();
        let url = format!("{authority}/{}", options.get_database().unwrap());
        two_bot_testsupport::guard_database_url(&url).unwrap();
        url
    };
    let live_url = fixture_url(&live);
    let copy_url = fixture_url(&copy);
    let receipt = format!(
        "{} {} {} {}",
        receipt.at.format(&Rfc3339).unwrap(),
        receipt.baseline,
        receipt.change.raw,
        receipt.change.days
    );
    for (restore_url, success) in [(&live_url, false), (&copy_url, true)] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_backfill-metadata"));
        command
            .env_clear()
            .env("TWO_DATABASE_URL", &live_url)
            .env("TWO_DATABASE_TLS", "local-only")
            .env("TWO_ANALYTICS_BACKFILL_ENABLED", "1")
            .env("STATBOT_COPY_DATABASE_URL", restore_url)
            .arg(format!("--guild={}", first.guild))
            .arg(format!("--channel={}", first.channel))
            .args([
                "--protected-history=restore",
                "--max-rows=2",
                "--restore-receipt",
                &receipt,
            ]);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{stderr}");
        if success {
            assert_eq!(output.stdout, b"Scoped backfill restore verified.\n");
        } else {
            assert!(
                stderr.contains("Restore copy must be isolated."),
                "{stderr}"
            );
            assert_eq!(first.cursor(live.pool()).await.unwrap(), Some(rows[1].id));
        }
    }
    assert_eq!(first.cursor(live.pool()).await.unwrap(), None);
    live.close().await.unwrap();
    copy.close().await.unwrap();
}

#[tokio::test]
async fn protected_preview_checks_the_cursor_and_leaves_expired_history_untouched() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
    let db = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let options = db.pool().connect_options();
    let (authority, _) = url.rsplit_once('/').unwrap();
    let fixture_url = format!("{authority}/{}", options.get_database().unwrap());
    two_bot_testsupport::guard_database_url(&fixture_url).unwrap();

    for (checkpoint, success, diagnostic) in [
        (
            "2",
            false,
            "Stored cursor differs from the requested checkpoint.",
        ),
        (
            "start",
            true,
            "dry-run: 0 source rows, no history writes. Stored cursor: start (unset).\n",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_backfill-metadata"));
        command
            .env_clear()
            .env("TWO_DATABASE_URL", &fixture_url)
            .env("TWO_DATABASE_TLS", "local-only")
            .env("DISCORD_TOKEN", "test-token-protected-preview")
            .args([
                "--protected-history=dry-run",
                "--guild=10000000000000010",
                "--channel=20",
                "--max-rows=1",
                "--before=1",
                "--expected-cursor",
                checkpoint,
            ]);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.success(), success, "{:?}", output.stderr);
        if success {
            assert_eq!(String::from_utf8_lossy(&output.stdout), diagnostic);
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
            assert!(output.stdout.is_empty());
        }
    }

    let empty: bool = sqlx::query_scalar(
        "SELECT NOT (EXISTS (SELECT FROM event_store)
                  OR EXISTS (SELECT FROM backfill_metadata_daily_counts)
                  OR EXISTS (SELECT FROM backfill_cursors))",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(empty);
    db.close().await.unwrap();
}

#[tokio::test]
async fn page_splits_by_age_and_checkpoints_atomically_without_author_leaks() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
    let db = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let pool = db.pool();
    let scope = HistoryChannel {
        guild: Id::new(10_000_000_000_000_010),
        channel: Id::new(20),
    };
    let guild = scope.guild.to_string();
    let opted_back_in = 10_000_000_000_000_044_u64;
    let member = opted_back_in.to_string();
    let service = CutoverDb::from_pool(pool.clone());
    opt_out_member(&service, &guild, &member, "operator")
        .await
        .unwrap();
    assert!(opt_back_in(&service, &guild, &member).await.unwrap());
    let now: OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(pool)
        .await
        .unwrap();
    let fresh = now - Duration::days(29);
    let nearing_expiry = now - Duration::days(30) + Duration::minutes(7);
    let old = now - Duration::days(31);
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1,'30'), ('11','40')")
        .bind(&guild)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO retention_deletion_requests
            (request_id, guild_id, user_id, status, completed_at, receipt_id)
         VALUES ('completed', $1, '42', 'completed', now(), 'receipt'),
                ('pending', $1, '43', 'pending', NULL, NULL)",
    )
    .bind(&guild)
    .execute(pool)
    .await
    .unwrap();
    let page = [
        message(fresh, 7, Some(opted_back_in)),
        message(fresh, 6, Some(42)),
        message(fresh, 5, Some(43)),
        message(fresh, 4, Some(40)),
        message(fresh, 3, Some(30)),
        message(fresh, 2, None),
        message(fresh, 1, Some(41)),
        message(nearing_expiry, 1, Some(40)),
        message(old, 9, Some(40)),
        message(old, 8, Some(30)),
        message(old, 7, Some(42)),
        message(old, 6, Some(43)),
        message(old, 5, Some(opted_back_in)),
    ];
    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, activity_enabled) VALUES ($1, false)",
    )
    .bind(&guild)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        scope.record_page(pool, None, &page).await,
        Err(HistoryError::Invalid)
    ));
    assert_eq!(scope.cursor(pool).await.unwrap(), None);
    sqlx::query("UPDATE guild_analytics_settings SET activity_enabled = true WHERE guild_id = $1")
        .bind(&guild)
        .execute(pool)
        .await
        .unwrap();
    // A gateway delivery for the same message wins first.
    sqlx::query("INSERT INTO event_store (event_type, guild_id, channel_id, message_id, user_id, event_time, dedup_key)
                 VALUES ('MESSAGE_CREATE', $3, '20', $1, '41', $2, 'activity:message:' || $3 || ':20:' || $1)")
        .bind(page[6].id.to_string()).bind(fresh).bind(&guild).execute(pool).await.unwrap();
    assert!(matches!(
        scope.record_page(pool, None, &[]).await,
        Err(HistoryError::Invalid)
    ));
    let (a, b) = tokio::join!(
        scope.record_page(pool, None, &page),
        scope.record_page(pool, None, &page)
    );
    assert!(matches!(
        (a, b),
        (Ok(_), Err(HistoryError::Concurrent)) | (Err(HistoryError::Concurrent), Ok(_))
    ));
    let cursor: Option<Id<MessageMarker>> = scope.cursor(pool).await.unwrap();
    assert_eq!(cursor, page.last().map(|row| row.id));
    assert!(matches!(
        scope.record_page(pool, cursor, &page).await,
        Err(HistoryError::Invalid)
    ));
    let authors: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM event_store ORDER BY user_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(authors, ["40", "41"]);
    let old_count: i64 = sqlx::query_scalar(
        "SELECT message_count FROM backfill_metadata_daily_counts WHERE day = $1",
    )
    .bind(old.date())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(old_count, 1);

    let older_page = [
        message(old, 4, Some(40)),
        message(now - Duration::days(366), 1, Some(40)),
    ];
    // Force an overflow in the derived write and verify that the cursor rolls back.
    sqlx::query(
        "UPDATE backfill_metadata_daily_counts SET message_count = 9223372036854775807 WHERE day = $1",
    )
    .bind(old.date())
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        scope.record_page(pool, cursor, &older_page).await,
        Err(HistoryError::Database)
    ));
    assert_eq!(scope.cursor(pool).await.unwrap(), cursor);
    sqlx::query("UPDATE backfill_metadata_daily_counts SET message_count = 1 WHERE day = $1")
        .bind(old.date())
        .execute(pool)
        .await
        .unwrap();
    scope.record_page(pool, cursor, &older_page).await.unwrap();
    let counts: Vec<(String, String, time::Date, i64)> = sqlx::query_as(
        "SELECT guild_id, channel_id, day, message_count FROM backfill_metadata_daily_counts ORDER BY day",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        counts,
        [
            (guild.clone(), "20".into(), old.date(), 2),
            (guild, "20".into(), nearing_expiry.date(), 1),
        ]
    );
    db.close().await.unwrap();
}
