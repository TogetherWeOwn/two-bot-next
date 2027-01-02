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
fn guide_checks_export_size_offline_before_import() {
    let (before_apply, _) = GUIDE.split_once(" --apply --").expect("import command");
    let check = before_apply
        .lines()
        .find_map(|line| line.trim().strip_prefix("rollback-delta import "))
        .expect("the guide must check the export offline before the import");
    assert!(before_apply.contains("64 MiB") && before_apply.contains(" 1 MiB"));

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
    let large_file = run(&part.repeat(16));
    let valid_part = run(&part);
    let large_line = run(&row(1024 * 1024));
    std::fs::remove_dir_all(dir).unwrap();

    assert_eq!(large_file.status.code(), Some(2));
    assert!(valid_part.status.success());
    assert_eq!(large_line.status.code(), Some(2));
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
               CREATE TABLE later_names (id int PRIMARY KEY, t int, rows int, payload text);
               CREATE SEQUENCE later_seq;
               CREATE SEQUENCE later_steps;
               INSERT INTO later_names VALUES (1, 5, 5, 'a'), (2, 5, 5, NULL), (3, 5, 5, '');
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
           UPDATE later_names SET payload = 'b' WHERE id = 1;
           UPDATE later_names SET payload = '' WHERE id = 2;
           ALTER SEQUENCE later_steps INCREMENT 2;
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
        "missing keyless n=1",
        "different later_names id=1",
        "different later_names id=2",
        "other columns or another key in table lfg_posts",
        "missing table only_here",
        "behind sequence later_seq: the source is at 42",
        "other settings of sequence later_steps",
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

/// A copy missing a trigger, foreign key, or index must fail, and a descending
/// sequence must be compared in the direction it runs.
#[tokio::test]
async fn compare_checks_triggers_constraints_indexes_and_descending_sequences() -> TestResult {
    let (source, restored) = (guide_database().await, guide_database().await);
    let setup = "CREATE FUNCTION touch_noop() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RETURN NEW; END; $$;
                 CREATE TABLE trig_drop (id int PRIMARY KEY);
                 CREATE TRIGGER trg_drop AFTER INSERT ON trig_drop
                     FOR EACH ROW EXECUTE FUNCTION touch_noop();
                 CREATE TABLE trig_disable (id int PRIMARY KEY);
                 CREATE TRIGGER trg_disable AFTER INSERT ON trig_disable
                     FOR EACH ROW EXECUTE FUNCTION touch_noop();
                 CREATE TABLE fk_parent (id int PRIMARY KEY);
                 CREATE TABLE fk_child (
                     id int PRIMARY KEY,
                     parent_id int,
                     CONSTRAINT fk_child_parent FOREIGN KEY (parent_id) REFERENCES fk_parent(id)
                 );
                 CREATE TABLE idx_check (id int PRIMARY KEY, val int);
                 CREATE INDEX idx_check_val ON idx_check (val);
                 CREATE SEQUENCE desc_behind_seq AS bigint
                     INCREMENT BY -1 MINVALUE -100 MAXVALUE -1 START -1;
                 CREATE SEQUENCE desc_ahead_seq AS bigint
                     INCREMENT BY -1 MINVALUE -100 MAXVALUE -1 START -1;";
    for db in [&source, &restored] {
        sqlx::raw_sql(setup).execute(db.pool()).await?;
    }
    assert_eq!(compare_command(&source, &restored).0, Some(0));

    sqlx::raw_sql(
        "SELECT setval('desc_behind_seq', -42);
         SELECT setval('desc_ahead_seq', -10);",
    )
    .execute(source.pool())
    .await?;
    sqlx::raw_sql(
        "DROP TRIGGER trg_drop ON trig_drop;
         ALTER TABLE trig_disable DISABLE TRIGGER trg_disable;
         ALTER TABLE fk_child DROP CONSTRAINT fk_child_parent;
         DROP INDEX idx_check_val;
         SELECT setval('desc_behind_seq', -10);
         SELECT setval('desc_ahead_seq', -42);",
    )
    .execute(restored.pool())
    .await?;

    let (code, lines, _) = compare_command(&source, &restored);
    let expected = [
        "other constraints on table fk_child",
        "other indexes on table idx_check",
        "other triggers on table trig_disable",
        "other triggers on table trig_drop",
        "behind sequence desc_behind_seq: the source is at -42",
    ];
    let found: Vec<&str> = lines.lines().collect();
    assert_eq!(
        (code, found.as_slice()),
        (Some(3), expected.as_slice()),
        "{lines}"
    );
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

    let same =
        "TRUNCATE gateway_starts; INSERT INTO gateway_starts (started_at) VALUES ('2026-08-01')";
    for (on_source, on_restored) in [(start, start), (same, same)] {
        sqlx::raw_sql("DELETE FROM gateway_starts")
            .execute(source.pool())
            .await?;
        for (db, sql) in [(&source, on_source), (&restored, on_restored)] {
            sqlx::raw_sql(sql).execute(db.pool()).await?;
        }
        let (code, lines, _) = compare_command(&source, &restored);
        assert_eq!(code, Some(3), "{lines}");
        assert!(lines.starts_with("different gateway_starts "), "{lines}");
    }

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

/// Only the end of a proof is accepted. Everything else is as in the source, or named.
#[tokio::test]
async fn compare_accepts_only_the_end_of_a_proof() -> TestResult {
    let (source, restored) = (guide_database().await, guide_database().await);
    let run = |on_source: String, on_restored: String| {
        let (source, restored) = (&source, &restored);
        async move {
            // The source wrote for the last time on August 1.
            let start = "TRUNCATE members, moderation_scheduled_unbans, music_member_erasure_fences,
                    privacy_opt_out_audit, member_erasure_audit, steam_member_links, gateway_sessions,
                    gateway_onboarding_jobs, guild_settings, retention_guild_purge_queue,
                    retention_deletion_requests, voice_create_reservations,
                    automod_delivery_claims CASCADE;
                INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
                VALUES ('1', 0, 's', 1, 'wss://example.test', '2026-08-01');";
            for (db, sql) in [(source, on_source), (restored, on_restored)] {
                sqlx::raw_sql(start).execute(db.pool()).await?;
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(db.pool())
                    .await?;
            }
            Ok::<_, sqlx::Error>(compare_command(source, restored))
        }
    };
    let member = |proven: &str| {
        format!(
            "INSERT INTO members (guild_id, member_id, joined_at, stay_proven)
             VALUES ('1', '7', '2026-07-01', {proven});"
        )
    };
    let job = |payload: &str| {
        format!(
            "INSERT INTO gateway_onboarding_jobs
                 (id, guild_id, shard_id, session_id, seq, occurred_at_ms, payload)
             VALUES (1, '1', 0, 's', 1, 1, '{payload}');"
        )
    };
    let unban = |state: &str, uncertain: bool| {
        format!(
            "INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at,
                 reason, state, created_at, dispatch_uncertain)
             VALUES ('r', '1', '7', '2026-09-01', 'x', '{state}', '2026-07-01', {uncertain});"
        )
    };
    let cutoff = |at: &str| {
        format!("INSERT INTO music_member_erasure_fences VALUES ('1', sha256('7'), '{at}');")
    };
    let opt_out = |actor: &str, at: &str| {
        format!(
            "INSERT INTO privacy_opt_out_audit (id, guild_id, member_id, actor, opted_out_at)
             VALUES (1, '1', '7', '{actor}', '{at}');"
        )
    };
    let erasure = |actor: &str, at: &str| {
        format!("INSERT INTO member_erasure_audit (actor, erased_at) VALUES ('{actor}', '{at}');")
    };
    let link = |member: &str| {
        format!("INSERT INTO steam_member_links VALUES ('1', '{member}', '9', '2026-07-01');")
    };
    // The trigger takes the next token, and both sequences end at the same place.
    let setting = |before: i64| {
        format!(
            "SELECT setval('guild_settings_cas_seq', {before});
             INSERT INTO guild_settings (guild_id, key, value, updated_by, updated_at)
             VALUES ('1', 'k', '1', '5', '2026-07-01');
             SELECT setval('guild_settings_cas_seq', -90);"
        )
    };
    let purge = |id: u8| {
        format!(
            "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at, removal_id)
             VALUES ('2', '2026-07-01', '00000000-0000-4000-8000-00000000000{id}');"
        )
    };
    let claim = |result: &str| {
        format!(
            "INSERT INTO automod_delivery_claims (guild_id, message_id, delivery_kind, dry_run,
                 request_hash, claim_token, claimed_at, result_json)
             VALUES ('1', '8', 'create', FALSE, 'h', 'c', '2026-07-01', {result});"
        )
    };
    let request = "INSERT INTO retention_deletion_requests
            (request_id, guild_id, user_id, requested_at, review_id)
        VALUES ('r', '1', '7', '2026-07-01', '00000000-0000-4000-8000-000000000000');"
        .to_owned();
    let room =
        "INSERT INTO voice_create_reservations (id, guild_id, user_id, created_at, channel_id)
        VALUES (1, '1', '7', '2026-07-01', '22');";
    let none = String::new;

    let with_proof = job(r#"{"Welcome":{"member_id":7,"proven_join_ms":5}}"#);
    let without = job(r#"{"Welcome":{"member_id":7}}"#);
    let spaced = job(r#"{"Welcome": {"member_id": 7, "proven_join_ms": 5}}"#);
    let escaped = job(r#"{"Welcome":{"member_id":7,"proven\u005fjoin_ms":5}}"#);
    // Members choose their names. These say nothing about a proof.
    let named = job(r#"{"Goodbye":{"username":"proven_join_ms","member_id":7}}"#);
    let quoted = job(r#"{"Goodbye":{"username":"\"proven_join_ms\":\u0041\"","member_id":7}}"#);
    let cut_off = job(r#"{"Welcome":{"proven_join_ms":5,"username":"#);
    let mut wrong = Vec::new();
    let (backup, recovery) = ("2026-07-01", "2026-08-02");
    for (name, on_source, on_restored, safe) in [
        ("proof ended", member("TRUE"), member("NULL"), true),
        ("proof kept", member("TRUE"), member("TRUE"), false),
        ("proof new", member("NULL"), member("TRUE"), false),
        ("job, ended", with_proof.clone(), without.clone(), true),
        ("job, same", without.clone(), without, true),
        ("job, kept", with_proof.clone(), with_proof, false),
        ("job, spaced", spaced.clone(), spaced, false),
        ("job, escaped", escaped.clone(), escaped, false),
        ("job, only a name", named.clone(), named, true),
        ("job, a quoted name", quoted.clone(), quoted, true),
        ("job, cut off", cut_off.clone(), cut_off, false),
        (
            "unban",
            unban("pending", false),
            unban("pending", false),
            true,
        ),
        (
            "quarantined",
            unban("pending", false),
            unban("quarantined", false),
            false,
        ),
        (
            "quarantine undone",
            unban("quarantined", false),
            unban("pending", false),
            false,
        ),
        (
            "running",
            unban("running", false),
            unban("quarantined", true),
            false,
        ),
        (
            "running, said sure",
            unban("running", false),
            unban("quarantined", false),
            false,
        ),
        ("cutoff, same", cutoff(backup), cutoff(backup), true),
        // The bot refuses what a member did before these times.
        ("cutoff, later", cutoff(backup), cutoff(recovery), false),
        ("cutoff, earlier", cutoff(recovery), cutoff(backup), false),
        ("cutoff, new", none(), cutoff(recovery), false),
        ("cutoff, lost", cutoff(backup), none(), false),
        (
            "opt-out, repeated",
            none(),
            opt_out("restore:5", recovery),
            false,
        ),
        ("opt-out, lost", opt_out("member", backup), none(), false),
        (
            "erasure, repeated",
            none(),
            erasure("restore:5", recovery),
            false,
        ),
        ("erasure, unmarked", none(), erasure("5", recovery), false),
        ("erasure, lost", erasure("5", backup), none(), false),
        ("cleared", link("7") + &link("8"), none(), false),
        ("cleared in part", link("7") + &link("8"), link("7"), false),
        ("token, same", setting(-10), setting(-10), true),
        ("token, new", setting(-10), setting(-20), false),
        ("token, given out before", setting(-10), setting(-5), false),
        ("purge", purge(1), purge(1), true),
        ("purge, other name", purge(1), purge(2), false),
        ("claim", claim("NULL"), claim("NULL"), true),
        ("claim, other result", claim("NULL"), claim("'null'"), false),
        ("request", request.clone(), request.clone(), true),
        (
            "request, member gone",
            request.clone() + &member("NULL"),
            request.clone(),
            false,
        ),
        ("request, room gone", request.clone() + room, request, false),
    ] {
        let (code, lines, summary) = run(on_source, on_restored).await?;
        if code != Some(if safe { 0 } else { 3 }) {
            wrong.push(format!("{name}: {code:?}\n{lines}{summary}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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

/// A backup file that cannot be used must not turn into an export by time.
#[test]
fn cli_refuses_an_unusable_backup_without_a_database() {
    let not_a_backup = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    for backup in ["", "/nonexistent/backup.ndjson.gz", not_a_backup] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .args(["--since", "2026-01-01T00:00:00Z", "--backup", backup])
            .output()
            .expect("rollback-delta binary");
        assert_eq!(output.status.code(), Some(2), "{backup:?}");
        assert!(output.stdout.is_empty(), "{backup:?}");
        let message = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(message.contains("backup"), "{backup:?}: {message}");
    }
}
