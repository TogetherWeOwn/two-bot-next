//! Complete-schema backup acceptance on the actual cutover migrations.
//!
//! Default (not ignored) tests; CI's integration step enables `db` and supplies
//! TWO_TEST_DATABASE_URL. Only an absent variable skips: invalid configuration,
//! failed migrations and connection errors fail through TestDatabase's guards.
//! No placeholder legacy tables or application/staging database connections.

#![cfg(feature = "db")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::{PgConnection, PgPool, Row};
use two_bot_core::backup::dump::{dump, restore, DbDumpError};
use two_bot_core::backup::dump_file::{
    finish_gzip, inspect, is_destination_owned, new_encoder, write_line, DumpContents,
    DumpTableInfo, SequenceMark, DESTINATION_OWNED_COLUMNS, DUMP_TABLES, DUMP_VERSION,
    EXCLUDED_TABLES, OPTIONAL_LEGACY_TABLES, ROWLESS_ALLOCATORS, V18_ADDED_TABLES,
    V19_ADDED_TABLES, V20_ADDED_TABLES,
};
use two_bot_core::realtime_wire::{watermark, Id};
use two_bot_core::voice_access::{
    may_create_room, may_use_command, AccessControls, AccessDecision, AccessDenyReason,
    AccessMember,
};
use two_bot_testsupport::TestDatabase;

static CUTOVER_MIGRATIONS: Migrator = sqlx::migrate!("../cutover/migrations");

async fn database() -> Option<TestDatabase> {
    database_with_migrations(&CUTOVER_MIGRATIONS).await
}

async fn database_with_migrations(migrations: &Migrator) -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(std::env::VarError::NotPresent) => {
            eprintln!("SKIP backup_schema_roundtrip: TWO_TEST_DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("invalid test bootstrap configuration: {error}"),
    };
    let db = TestDatabase::create(&url, migrations)
        .await
        .expect("create and migrate isolated test database");
    sqlx::raw_sql(include_str!(
        "../../store/migrations/0406_rollback_journal.sql"
    ))
    .execute(db.pool())
    .await
    .unwrap();
    Some(db)
}

struct ArchiveDirectory(PathBuf);

impl ArchiveDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::var_os("PAPERCLIP_RUN_SCRATCH_DIR")
            .or_else(|| std::env::var_os("RUNNER_TEMP"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = root.join(format!(
            "two-bot-backup-schema-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).expect("exclusively create test archive directory");
        Self(directory)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for ArchiveDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn audited(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

async fn actual_tables(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p', 'f') \
         ORDER BY c.relname::text COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn covered_tables(pool: &PgPool) -> Vec<String> {
    actual_tables(pool)
        .await
        .into_iter()
        .filter(|name| DUMP_TABLES.contains(&name.as_str()))
        .collect()
}

async fn current_archive(pool: &PgPool, directory: &ArchiveDirectory) -> DumpContents {
    let path = directory.path("current-source.ndjson.gz");
    dump(pool, &path).await.unwrap();
    inspect(&path).unwrap()
}

const ATTENDANCE_TABLES: [&str; 2] = ["event_attendance_windows", "event_voice_sessions"];

async fn seed(pool: &PgPool) {
    // raw_sql is the documented multi-statement API, executed as a transaction.
    // https://docs.rs/sqlx/0.9.0/sqlx/fn.raw_sql.html
    sqlx::raw_sql(include_str!("fixtures/backup_schema_seed.sql"))
        .execute(pool)
        .await
        .expect("seed every active migrated backup table with valid rows");
    sqlx::raw_sql(include_str!(
        "../../cutover/tests/fixtures/voice_seeding_erasure.sql"
    ))
    .execute(pool)
    .await
    .expect("seed voice seeding rewards, details and preferences");
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (id TEXT PRIMARY KEY); \
         INSERT INTO schema_migrations VALUES ('legacy-ledger-diagnostic'), ('target-ledger'); \
         ALTER TABLE members ADD COLUMN backup_identity BIGINT GENERATED ALWAYS AS IDENTITY \
             (START WITH 17 INCREMENT BY 3) UNIQUE; \
         INSERT INTO members (guild_id, member_id, join_source, backup_identity) \
             OVERRIDING SYSTEM VALUE VALUES \
             ('100000000000000001', 'identity-source-member', 'explicit identity', 313);",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// Simulate a backup source that had not applied 0469 (and so not 0470
/// either). The seed's legacy voice rows are the pre-0469/0470 shape, so the
/// dump must record pre-0469 migration evidence; with the migrations
/// recorded, restore (correctly) treats the archive as post-cutover and
/// restores both voice stores verbatim instead of replaying the
/// translations.
async fn forget_voice_authority_migration(pool: &PgPool) {
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 469")
        .execute(pool)
        .await
        .unwrap();
}

/// The creation switch and guild-wide command role in
/// `voice_access_controls`, by guild: the columns the 0470 replay merges
/// (and the 0469 replay must not touch).
async fn voice_control_fields(pool: &PgPool) -> Vec<(String, bool, Option<String>)> {
    sqlx::query_as(
        "SELECT guild_id, room_creation_enabled, required_role_id \
         FROM voice_access_controls ORDER BY guild_id COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableSnapshot {
    columns: Vec<(String, String)>,
    rows: Vec<Vec<Option<String>>>,
}

type Snapshot = BTreeMap<String, TableSnapshot>;

/// Every archived column. Destination-owned columns are compared separately:
/// restore allocates them afresh by design (see [`assert_fresh_cas_tokens`]).
async fn snapshot(pool: &PgPool, tables: &[String]) -> Snapshot {
    let mut result = BTreeMap::new();
    for table in tables {
        let mut columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod) \
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = $1 \
               AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(!columns.is_empty(), "table {table} must exist");
        columns.retain(|(name, _)| !is_destination_owned(table, name));
        let cells = columns
            .iter()
            .map(|(name, _)| format!("{}::text", identifier(name)))
            .collect::<Vec<_>>();
        let order = cells
            .iter()
            .map(|cell| format!("{cell} COLLATE \"C\" NULLS LAST"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(audited(format!(
            "SELECT {} FROM {} ORDER BY {order}",
            cells.join(", "),
            identifier(table)
        )))
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (0..columns.len())
                .map(|index| row.get::<Option<String>, _>(index))
                .collect()
        })
        .collect();
        result.insert(table.clone(), TableSnapshot { columns, rows });
    }
    result
}

fn assert_archive_matches(contents: &DumpContents, expected: &Snapshot) {
    let names: BTreeSet<_> = contents
        .manifest
        .tables
        .iter()
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(names, expected.keys().map(String::as_str).collect());
    assert_eq!(contents.manifest.version, DUMP_VERSION);
    assert!(contents.manifest.missing_tables().is_empty());
    for table in &contents.manifest.tables {
        let expected = &expected[&table.name];
        assert!(
            !expected.rows.is_empty(),
            "seed fixture omitted {}",
            table.name
        );
        assert_eq!(
            table.count,
            expected.rows.len() as u64,
            "{} count",
            table.name
        );
        assert_eq!(
            table.columns,
            expected
                .columns
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            table.column_types,
            expected
                .columns
                .iter()
                .map(|(_, ty)| ty.clone())
                .collect::<Vec<_>>()
        );
        let rows: Vec<Vec<Option<String>>> = contents.buffers[&table.name]
            .iter()
            .map(|row| {
                assert_eq!(
                    row.len(),
                    table.columns.len(),
                    "{} complete row",
                    table.name
                );
                table
                    .columns
                    .iter()
                    .map(|column| match &row[column] {
                        Value::Null => None,
                        Value::String(value) => Some(value.clone()),
                        other => panic!("{}.{column}: unexpected encoded cell {other}", table.name),
                    })
                    .collect()
            })
            .collect();
        assert_eq!(rows, expected.rows, "{} ordered complete rows", table.name);
    }
    assert_eq!(
        contents.rows,
        expected
            .values()
            .map(|table| table.rows.len() as u64)
            .sum::<u64>()
    );
}

fn omit_populated_newer_tables(contents: &mut DumpContents, names: &[&str]) {
    for &name in names {
        let rows = contents.buffers.remove(name).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {name}");
        contents.manifest.tables.retain(|table| table.name != name);
        contents
            .manifest
            .sequence_marks
            .retain(|mark| mark.table != name);
    }
}

async fn assert_newer_tables_cleared(pool: &PgPool, names: &[&str], version: u32) {
    for &name in names {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            count, 0,
            "v{version} restore clears newer {name} target rows"
        );
    }
}

fn copy_contents(contents: &DumpContents) -> DumpContents {
    DumpContents {
        manifest: contents.manifest.clone(),
        buffers: contents.buffers.clone(),
        rows: contents.rows,
    }
}

fn write_archive(path: &Path, contents: &DumpContents) {
    write_raw_archive(path, contents);
    inspect(path).expect("test archive must pass file validation before reaching restore");
}

fn write_raw_archive(path: &Path, contents: &DumpContents) {
    let mut encoder = new_encoder();
    write_line(
        &mut encoder,
        &serde_json::to_value(&contents.manifest).unwrap(),
    )
    .unwrap();
    for (table, rows) in contents.buffers.iter().rev() {
        for row in rows.iter().rev() {
            write_line(
                &mut encoder,
                &json!({"kind":"row", "table":table, "data":row}),
            )
            .unwrap();
        }
    }
    write_line(&mut encoder, &json!({"kind":"end", "rows":contents.rows})).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    std::io::Write::write_all(&mut file, &finish_gzip(encoder).unwrap()).unwrap();
}

async fn triggers(pool: &PgPool) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT c.relname::text, t.tgname::text, t.tgenabled::text, pg_get_triggerdef(t.oid) \
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND NOT t.tgisinternal \
         ORDER BY c.relname::text, t.tgname::text",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Migrated application triggers. Restore suspends only the two settings guards; the CAS
/// allocator stays enabled so restored rows receive fresh tokens.
fn assert_restore_triggers(triggers: &[(String, String, String, String)]) {
    assert_eq!(
        triggers
            .iter()
            .map(|(table, name, _, _)| (table.as_str(), name.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("event_store", "trg_event_store_check_opt_out"),
            ("gateway_sessions", "gateway_00_lock_funnel_tables"),
            ("gateway_sessions", "gateway_apply_funnel"),
            ("guild_settings", "trg_guild_settings_revision"),
            ("guild_settings", "trg_guild_settings_version"),
            (
                "guild_settings_audit",
                "trg_guild_settings_audit_append_only"
            ),
            ("leaderboard_hides", "trg_leaderboard_hides_rev"),
            ("member_exclusions", "trg_member_exclusions_hide_rev"),
            ("members", "trg_members_unset_stay_proof"),
            ("privacy_opt_outs", "trg_privacy_opt_outs_hide_rev"),
            ("scheduled_messages", "trg_scheduled_reset_slot"),
            ("ticket_transcripts", "trg_ticket_transcript_keep_promise"),
            ("web_contract_meta", "trg_web_contract_meta_hide_rev"),
        ],
        "every migrated application trigger exists"
    );
}

/// Next token guild_settings_cas_seq would issue. It descends and is never
/// reseeded, so every token issued so far is strictly greater.
async fn next_cas_token(pool: &PgPool) -> i64 {
    let (last, called): (i64, bool) =
        sqlx::query_as("SELECT last_value, is_called FROM guild_settings_cas_seq")
            .fetch_one(pool)
            .await
            .unwrap();
    if called {
        last - 1
    } else {
        last
    }
}

async fn cas_tokens(pool: &PgPool) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT guild_id, key, cas_version FROM guild_settings \
         ORDER BY guild_id COLLATE \"C\", key COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A committed restore is a genuine write: every restored row carries a token
/// allocated after `next_before`, so no token issued before it still matches.
async fn assert_fresh_cas_tokens(pool: &PgPool, next_before: i64) {
    let tokens = cas_tokens(pool).await;
    assert!(!tokens.is_empty(), "seeded settings exercise CAS");
    let distinct: BTreeSet<i64> = tokens.iter().map(|(_, _, token)| *token).collect();
    assert_eq!(
        distinct.len(),
        tokens.len(),
        "restored CAS tokens are distinct"
    );
    assert!(
        distinct.iter().all(|token| *token <= next_before),
        "restore must invalidate every earlier CAS token: {tokens:?}, next before {next_before}"
    );
    assert!(next_cas_token(pool).await < next_before);
}

async fn set_guard_modes(pool: &PgPool, revision: &str, audit: &str) {
    for (table, trigger, mode) in [
        ("guild_settings", "trg_guild_settings_revision", revision),
        (
            "guild_settings_audit",
            "trg_guild_settings_audit_append_only",
            audit,
        ),
    ] {
        let action = match mode {
            "O" => "ENABLE",
            "A" => "ENABLE ALWAYS",
            "R" => "ENABLE REPLICA",
            "D" => "DISABLE",
            _ => panic!("invalid test trigger mode"),
        };
        sqlx::query(audited(format!(
            "ALTER TABLE {table} {action} TRIGGER {trigger}"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
}

fn assert_sqlstate(error: &sqlx::Error, code: &str) {
    assert_eq!(
        error
            .as_database_error()
            .expect("database constraint/trigger error")
            .code()
            .as_deref(),
        Some(code),
        "{error}"
    );
}

async fn assert_guards_work(pool: &PgPool) {
    let mut tx = pool.begin().await.unwrap();
    let before: i64 =
        sqlx::query_scalar("SELECT revision FROM guild_settings_revision WHERE singleton = TRUE")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let updated = sqlx::query("UPDATE guild_settings SET updated_by = 'guard-probe' WHERE (guild_id, key) = (SELECT guild_id, key FROM guild_settings ORDER BY guild_id, key LIMIT 1)").execute(&mut *tx).await.unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let after: i64 =
        sqlx::query_scalar("SELECT revision FROM guild_settings_revision WHERE singleton = TRUE")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(after, before + 1, "revision trigger remains functional");
    tx.rollback().await.unwrap();
    for statement in [
        "UPDATE guild_settings_audit SET actor = 'forbidden'",
        "DELETE FROM guild_settings_audit",
        "TRUNCATE guild_settings_audit",
    ] {
        let error = sqlx::query(audited(statement.to_owned()))
            .execute(pool)
            .await
            .expect_err("append-only guard must still fire");
        assert_sqlstate(&error, "P0001");
        assert!(error.to_string().contains("append-only"), "{error}");
    }
}

#[derive(Debug)]
struct OwnedSequence {
    table: String,
    column: String,
    name: String,
    start: i64,
    increment: i64,
}

async fn owned_sequences(pool: &PgPool) -> Vec<OwnedSequence> {
    // pg_get_serial_sequence explicitly supports BOTH serial and identity.
    // https://www.postgresql.org/docs/16/functions-info.html
    let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT c.table_name::text, c.column_name::text, \
         pg_get_serial_sequence(format('%I.%I', c.table_schema, c.table_name), c.column_name), \
         s.seqstart, s.seqincrement FROM information_schema.columns c \
         JOIN pg_sequence s ON s.seqrelid = \
           pg_get_serial_sequence(format('%I.%I', c.table_schema, c.table_name), c.column_name)::regclass \
         WHERE c.table_schema = current_schema() ORDER BY c.table_name, c.ordinal_position",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .filter(|(table, _, _, _, _)| DUMP_TABLES.contains(&table.as_str()))
        .map(|(table, column, name, start, increment)| OwnedSequence {
            table,
            column,
            name,
            start,
            increment,
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct SequenceSnapshot {
    name: String,
    definition: (i64, i64, i64, i64, i64, bool),
    value: (i64, bool),
}

/// Transactional sequence state. guild_settings_cas_seq is left out: nextval is
/// not transactional, so a rolled-back settings write can consume CAS tokens.
/// Tests assert that sequence only descends instead ([`next_cas_token`]).
async fn sequence_snapshot(pool: &PgPool) -> Vec<SequenceSnapshot> {
    let rows: Vec<(String, i64, i64, i64, i64, i64, bool)> = sqlx::query_as(
        "SELECT format('%I.%I', n.nspname, c.relname), s.seqstart, s.seqincrement, \
         s.seqmin, s.seqmax, s.seqcache, s.seqcycle FROM pg_sequence s \
         JOIN pg_class c ON c.oid = s.seqrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relname <> 'guild_settings_cas_seq' \
         ORDER BY c.relname::text",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut snapshots = Vec::new();
    for (name, start, increment, min, max, cache, cycle) in rows {
        // `name` is fully qualified and already identifier-quoted by format('%I').
        let value = sqlx::query_as(audited(format!("SELECT last_value, is_called FROM {name}")))
            .fetch_one(pool)
            .await
            .unwrap();
        snapshots.push(SequenceSnapshot {
            name,
            definition: (start, increment, min, max, cache, cycle),
            value,
        });
    }
    snapshots
}

/// The value `sequence` would hand out next, without consuming it.
async fn sequence_next(pool: &PgPool, sequence: &str) -> i64 {
    let increment: i64 =
        sqlx::query_scalar("SELECT seqincrement FROM pg_sequence WHERE seqrelid = $1::regclass")
            .bind(sequence)
            .fetch_one(pool)
            .await
            .unwrap();
    // `sequence` comes from pg_get_serial_sequence (already quoted) or a literal.
    let (last, called): (i64, bool) = sqlx::query_as(audited(format!(
        "SELECT last_value, is_called FROM {sequence}"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    if called {
        last + increment
    } else {
        last
    }
}

/// Per owned allocator, the furthest of the target's own next value and the
/// archive's mark. Restore must not hand out anything before it.
async fn allocation_floors(
    pool: &PgPool,
    marks: &[SequenceMark],
) -> BTreeMap<(String, String), i64> {
    let mut floors = BTreeMap::new();
    for sequence in owned_sequences(pool).await {
        assert!(sequence.increment > 0, "owned allocators ascend");
        let own = sequence_next(pool, &sequence.name).await;
        let marked = marks
            .iter()
            .find(|mark| mark.table == sequence.table && mark.column == sequence.column)
            .map_or(own, |mark| mark.next().unwrap());
        floors.insert((sequence.table, sequence.column), own.max(marked));
    }
    floors
}

async fn allocate_owned_sequences(
    pool: &PgPool,
    empty: bool,
    floors: &BTreeMap<(String, String), i64>,
) -> BTreeMap<(String, String), (i64, i64)> {
    let mut allocated = BTreeMap::new();
    for sequence in owned_sequences(pool).await {
        let shared = if (sequence.table.as_str(), sequence.column.as_str())
            == ("moderation_member_bans", "generation")
        {
            " UNION ALL SELECT MAX(retry_generation)::bigint FROM moderation_scheduled_unbans"
        } else {
            ""
        };
        let maximum: Option<i64> = sqlx::query_scalar(audited(format!(
            "SELECT MAX(edge) FROM (SELECT MAX({})::bigint AS edge FROM {}{shared}) AS edges",
            identifier(&sequence.column),
            identifier(&sequence.table)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            maximum.is_none(),
            empty,
            "{}.{} emptiness",
            sequence.table,
            sequence.column
        );
        let edge = maximum.map_or(sequence.start, |maximum| maximum + sequence.increment);
        let floor = floors[&(sequence.table.clone(), sequence.column.clone())];
        let expected = edge.max(floor);
        let next: i64 = sqlx::query_scalar("SELECT nextval($1::regclass)")
            .bind(&sequence.name)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            next, expected,
            "{}.{} allocation after restore",
            sequence.table, sequence.column
        );
        allocated.insert(
            (sequence.table, sequence.column),
            (next, sequence.increment),
        );
    }
    assert!(allocated.contains_key(&("internal_idempotency".into(), "intent_id".into())));
    assert!(allocated.contains_key(&("internal_action_log".into(), "audit_id".into())));
    if let Some((_, increment)) = allocated.get(&("members".into(), "backup_identity".into())) {
        assert_eq!(*increment, 3, "test identity uses a non-default increment");
    }
    allocated
}

async fn assert_default_inserts(
    pool: &PgPool,
    allocations: &BTreeMap<(String, String), (i64, i64)>,
) {
    // GENERATED ALWAYS must remain ALWAYS, while restore uses OVERRIDING SYSTEM VALUE.
    // https://www.postgresql.org/docs/16/sql-insert.html
    let inserts = [
        ("events", "id", "INSERT INTO events (event_type, guild_id, occurred_at, source, idempotency_key) VALUES ('member_join', '100000000000000001', now(), 'backup-test', 'post-restore:event') RETURNING id"),
        ("members", "backup_identity", "INSERT INTO members (guild_id, member_id) VALUES ('100000000000000001', 'post-restore-member') RETURNING backup_identity"),
        ("xp_awards", "id", "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at) VALUES ('100000000000000001', '100000000000000002', 'message', 5, now()) RETURNING id"),
        ("level_import_runs", "id", "INSERT INTO level_import_runs (guild_id, source, source_rows, unique_members, inserted, updated, unchanged, duplicate_rows, total_imported_xp, imported_at) VALUES ('100000000000000001', 'mee6', 1, 1, 1, 0, 0, 0, 100, now()) RETURNING id"),
        ("community_facts", "id", "INSERT INTO community_facts (guild_id, event_type, source_event_id, occurred_at, source, classifier_version, classification, matched_rule, idempotency_key) VALUES ('100000000000000001', 'rules_accepted', 'post-restore:fact', '2026-08-04T00:00:00.000Z', 'backup-test', 'classifier-v1', 'test', 'default', 'post-restore:fact') RETURNING id"),
        ("community_scorecard_runs", "id", "INSERT INTO community_scorecard_runs (guild_id, week_start, week_end, classifier_version, watermark, input_count, input_hash, idempotency_key, revision, run_status, coverage_state, evidence_state, scorecard_json, intervention_code, generated_at) VALUES ('100000000000000001', '2026-07-27T00:00:00.000Z', '2026-08-03T00:00:00.000Z', 'classifier-v1', 61, 7, 'post-restore-hash', 'post-restore:scorecard', 4, 'completed', 'complete', 'sufficient', '{}', 'maintain', '2026-08-04T00:00:00.000Z') RETURNING id"),
        ("guild_settings_audit", "id", "INSERT INTO guild_settings_audit (guild_id, key, new_value, actor) VALUES ('100000000000000001', 'TWO_FEEDS_ENABLED', 'true', 'post-restore') RETURNING id"),
        ("internal_idempotency", "intent_id", "INSERT INTO internal_idempotency (caller_hash, key_hash, action, payload_hash, state) VALUES (repeat('4', 64), repeat('5', 64), 'event.read', repeat('6', 64), 'in_flight') RETURNING intent_id"),
        ("internal_action_log", "audit_id", "INSERT INTO internal_action_log (intent_id, phase, caller_hash, action, resolved_role_id) VALUES (83, 'intent', repeat('b', 64), 'role.assign', '100000000000000010') RETURNING audit_id"),
        ("moderation_member_bans", "generation", "INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at) VALUES ('post-restore:ban', '100000000000000001', '100000000000000012', 'prepared', now()) RETURNING generation"),
        ("privacy_opt_out_audit", "id", "INSERT INTO privacy_opt_out_audit (guild_id, member_id) VALUES ('100000000000000001', '100000000000000002') RETURNING id"),
        ("event_store", "id", "INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key, presence_status, activity_type) VALUES ('PRESENCE_UPDATE', '100000000000000001', 'post-restore-member', now(), 'post-restore:event-store', 'online', 0) RETURNING id"),
        ("event_voice_sessions", "id", "INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at) VALUES ('100000000000000001', '100000000000000002', '100000000000000003', now()) RETURNING id"),
        ("voice_spark_events", "id", "INSERT INTO voice_spark_events (idempotency_key, guild_id, season_id, channel_id, starter_id, joiner_id, pair_low_id, pair_high_id, solo_wait_seconds, overlap_seconds, starter_xp, joiner_xp, occurred_at) VALUES ('post-restore:spark', '100000000000000001', '2026-Q4', '100000000000000003', '100000000000000002', '100000000000000003', '100000000000000002', '100000000000000003', 120, 300, 75, 50, now()) RETURNING id"),
    ];
    let cases: BTreeSet<(String, String)> = inserts
        .iter()
        .map(|(table, column, _)| (table.to_string(), column.to_string()))
        .collect();
    for key in allocations.keys() {
        assert!(
            cases.contains(key),
            "new owned sequences need a valid DEFAULT INSERT case: {key:?}"
        );
    }
    for (table, column, statement) in inserts {
        let Some((allocated, increment)) = allocations.get(&(table.to_owned(), column.to_owned()))
        else {
            continue;
        };
        let inserted: i64 = sqlx::query_scalar(audited(statement.to_owned()))
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            inserted,
            allocated + increment,
            "{table}.{column} default INSERT must not collide"
        );
    }
    let has_test_identity: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'members'::regclass AND attname = 'backup_identity')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    if !has_test_identity {
        return;
    }
    let identity: String = sqlx::query_scalar("SELECT attidentity::text FROM pg_attribute WHERE attrelid = 'members'::regclass AND attname = 'backup_identity'").fetch_one(pool).await.unwrap();
    assert_eq!(identity, "a", "restore must not weaken GENERATED ALWAYS");
    let error = sqlx::query("INSERT INTO members (guild_id, member_id, backup_identity) VALUES ('100000000000000001', 'forbidden-identity', 10000)").execute(pool).await.unwrap_err();
    assert_sqlstate(&error, "428C9");
}

/// Restore refuses a destination holding moderation history (TOG-10078): it
/// could forget post-backup Discord outcomes. These scenarios deliberately
/// replace a reused target, so discard its moderation evidence first, as a
/// disposable rehearsal target would. The fence itself is pinned below and in
/// backup_roundtrip.
async fn forget_moderation_history(pool: &PgPool) {
    sqlx::raw_sql(
        "TRUNCATE moderation_member_bans, moderation_scheduled_unbans, moderation_audit, \
         moderation_idempotency, moderation_warnings, moderation_channel_executions",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_voice_heat(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO voice_heat_hours VALUES ('2026-01-01 00:00Z', 3, 6, '2026-01-01 00:10Z')",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn assert_voice_heat_cleared(pool: &PgPool) {
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0, "restore clears excluded heat rows");
}

async fn dirty_target(pool: &PgPool) {
    seed_voice_heat(pool).await;
    sqlx::raw_sql(
        "UPDATE members SET join_source = 'target-only'; \
         INSERT INTO members (guild_id, member_id) VALUES ('100000000000000001', 'target-only-member'); \
         INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at) \
             VALUES ('100000000000000001', 'target-only-member', 'voice', now()); \
         UPDATE guild_settings SET updated_by = 'target-only'; \
         UPDATE guild_settings_revision SET revision = 9999; \
         INSERT INTO guild_settings_audit (id, guild_id, key, actor) VALUES (5000, 'target-only', 'target-only', 'target-only'); \
         INSERT INTO internal_discord_events (event_hash) VALUES (repeat('9', 64));",
    ).execute(pool).await.unwrap();
}

async fn seed_backfill_projection(pool: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO backfill_metadata_daily_counts VALUES ('10', '20', '2026-01-01', 3, now());
         INSERT INTO backfill_cursors (family, cursor) VALUES ('history-metadata:10:20', '99'), ('history', '88');",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn store_inventory_command() -> Command {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/store_table_inventory.py");
    let mut command = Command::new("python3");
    command.env("PYTHONDONTWRITEBYTECODE", "1").arg(script);
    command
}

#[tokio::test]
async fn music_restore_preserves_newer_fences_without_replaying_member_data() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(
        "INSERT INTO music_favorites (guild_id, member_user_id, recording_mbid)
            VALUES ('1', '2', '5acdcf55-7a17-4ade-af91-5c0ef50511a2');
         INSERT INTO music_member_settings VALUES ('1', '2', true);
         INSERT INTO music_play_history VALUES ('1', '5acdcf55-7a17-4ade-af91-5c0ef50511a2',
            '2', now(), 'queue');
         INSERT INTO music_member_erasure_fences VALUES
            ('1', sha256('1:2'::bytea), '2026-01-01 00:00Z'),
            ('1', sha256('1:3'::bytea), '2026-01-01 00:00Z'),
            ('1', sha256('1:4'::bytea), '2026-01-01 00:00Z');",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let path = directory.path("music-cutoff.ndjson.gz");
    let manifest = dump(pool, &path).await.unwrap();
    assert_eq!(
        manifest
            .tables
            .iter()
            .filter(|t| t.name.starts_with("music_"))
            .count(),
        1
    );
    sqlx::raw_sql(
        "UPDATE music_member_erasure_fences SET fenced_at = '2026-01-02 00:00Z'
            WHERE member_key = sha256('1:2'::bytea);
         UPDATE music_member_erasure_fences SET fenced_at = '2025-12-31 00:00Z'
            WHERE member_key = sha256('1:4'::bytea);
         DELETE FROM music_member_erasure_fences WHERE member_key = sha256('1:3'::bytea);",
    )
    .execute(pool)
    .await
    .unwrap();
    let report = restore(pool, &path).await.unwrap();
    assert!(report.ok);
    assert_eq!(report.restored["music_member_erasure_fences"], 3);
    let preserved: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM music_member_erasure_fences
                        WHERE member_key = sha256('1:2'::bytea) AND fenced_at = '2026-01-02 00:00Z')
            AND EXISTS (SELECT FROM music_member_erasure_fences
                        WHERE member_key = sha256('1:3'::bytea) AND fenced_at = '2026-01-01 00:00Z')
            AND EXISTS (SELECT FROM music_member_erasure_fences
                        WHERE member_key = sha256('1:4'::bytea) AND fenced_at = '2026-01-01 00:00Z')
            AND NOT EXISTS (SELECT FROM music_favorites)
            AND NOT EXISTS (SELECT FROM music_member_settings)
            AND NOT EXISTS (SELECT FROM music_play_history)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(preserved);
    db.close().await.unwrap();
}

const EXCLUDED_ALLOCATORS: [&str; 3] = [
    "gateway_onboarding_jobs_id_seq",
    "music_favorites_id_seq",
    "music_playlists_id_seq",
];

async fn excluded_next(pool: &PgPool) -> Vec<i64> {
    let mut next = Vec::new();
    for sequence in EXCLUDED_ALLOCATORS {
        next.push(sequence_next(pool, sequence).await);
    }
    next
}

fn readiness_probe(arguments: &[&std::ffi::OsStr]) -> String {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/rollback_readiness_probe.py");
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env_remove("STAGING_WORKER_URL")
        .arg(script)
        .args(arguments)
        .output()
        .unwrap();
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The probe's own live query result.
async fn live_sequences(connection: &mut PgConnection) -> Value {
    let query = readiness_probe(&["--print-sequences-query".as_ref()]);
    sqlx::query_scalar(audited(format!(
        "SELECT live::jsonb FROM ({}) AS result(live)",
        query.trim().trim_end_matches(';')
    )))
    .fetch_one(connection)
    .await
    .unwrap()
}

/// `(table, column)` of each entry, sorted, with repeats kept.
fn allocators(entries: &Value) -> Vec<(String, String)> {
    let mut keys: Vec<_> = entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let text = |key: &str| entry[key].as_str().unwrap().to_owned();
            (text("table"), text("column"))
        })
        .collect();
    keys.sort();
    keys
}

fn archive_text(path: &Path) -> String {
    let output = Command::new("gzip").arg("-dc").arg(path).output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// The probe's `sequences` line for the archive in `directory` and its own live query.
async fn sequences_verdict(pool: &PgPool, directory: &ArchiveDirectory) -> String {
    let live = live_sequences(&mut pool.acquire().await.unwrap()).await;
    verdict_for(&live, directory)
}

/// The same for the music sequences only. `seed` inserts explicit ids, so its other
/// sequences pass their marks on every restore and would crowd these out of the line.
async fn music_verdict(pool: &PgPool, directory: &ArchiveDirectory) -> String {
    let mut live = live_sequences(&mut pool.acquire().await.unwrap()).await;
    let rows = live.as_array_mut().unwrap();
    rows.retain(|row| row["table"].as_str().unwrap().starts_with("music_"));
    assert_eq!(rows.len(), 2);
    verdict_for(&live, directory)
}

fn verdict_for(live: &Value, directory: &ArchiveDirectory) -> String {
    let path = directory.path("live-sequences.json");
    std::fs::write(&path, live.to_string()).unwrap();
    readiness_probe(&[
        "--backup-dir".as_ref(),
        directory.0.as_os_str(),
        "--sequences".as_ref(),
        path.as_os_str(),
    ])
    .lines()
    .find(|line| line.contains(" sequences: "))
    .unwrap()
    .to_owned()
}

async fn use_music_ids(pool: &PgPool, favorites: i32, playlists: i32) {
    sqlx::query(
        "WITH favorites AS (INSERT INTO music_favorites (guild_id, member_user_id, recording_mbid)
            SELECT '1', '2', gen_random_uuid() FROM generate_series(1, $1))
         INSERT INTO music_playlists (guild_id, owner_user_id, name)
            SELECT '1', '2', gen_random_uuid()::text FROM generate_series(1, $2)",
    )
    .bind(favorites)
    .bind(playlists)
    .execute(pool)
    .await
    .unwrap();
}

/// A v21 copy of the archive at `path`: the last format without music positions.
fn write_v21(path: &Path, directory: &ArchiveDirectory) -> PathBuf {
    let mut old = inspect(path).unwrap();
    old.manifest.version = 21;
    old.manifest
        .sequence_marks
        .retain(|mark| !EXCLUDED_TABLES.contains(&mark.table.as_str()));
    let path = directory.path("two-funnel-v21.ndjson.gz");
    write_archive(&path, &old);
    path
}

#[tokio::test]
async fn journal_ids_survive_backup_without_journal_rows() {
    let (Some(source), Some(fresh)) = (database().await, database().await) else {
        return;
    };
    let pool = source.pool();
    sqlx::raw_sql(
        "INSERT INTO rollback_journal (table_name, row_identity, op, pre_image)
         VALUES ('events', '1', 'delete', 'private pre-image');
         INSERT INTO rollback_watermarks (table_name, last_journal_id) VALUES ('events', 1);
         SELECT nextval('rollback_journal_id_seq');",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let path = directory.path("two-funnel-journal.ndjson.gz");
    dump(pool, &path).await.unwrap();
    assert!(restore(fresh.pool(), &path).await.unwrap().ok);
    let allocate = "SELECT nextval('rollback_journal_id_seq')";
    let next: i64 = sqlx::query_scalar(allocate)
        .fetch_one(fresh.pool())
        .await
        .unwrap();
    assert_eq!(next, 3);
    let archive = inspect(&path).unwrap();
    for table in ["rollback_journal", "rollback_watermarks"] {
        assert!(!archive.buffers.contains_key(table));
        assert!(archive
            .manifest
            .tables
            .iter()
            .all(|info| info.name != table));
    }
    let verdict = sequences_verdict(pool, &directory).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");
    let issued: i64 = sqlx::query_scalar(allocate).fetch_one(pool).await.unwrap();
    assert_eq!(issued, 3);
    let verdict = sequences_verdict(pool, &directory).await;
    assert!(
        verdict.contains("rollback_journal.id (live 3 > manifest 2"),
        "{verdict}"
    );
    assert!(restore(pool, &path).await.unwrap().ok);
    let next: i64 = sqlx::query_scalar(allocate).fetch_one(pool).await.unwrap();
    assert_eq!(next, 4);
    let retained: (String, i64) = sqlx::query_as(
        "SELECT pre_image, last_journal_id FROM rollback_journal JOIN rollback_watermarks USING (table_name)",
    ).fetch_one(pool).await.unwrap();
    assert_eq!(retained, ("private pre-image".into(), 1));
    source.close().await.unwrap();
    fresh.close().await.unwrap();
}

/// Next ids are listed as [onboarding job, favorite, playlist].
#[tokio::test]
async fn excluded_allocators_agree_across_dump_restore_and_readiness() {
    let (Some(source), Some(fresh), Some(older), Some(ahead)) = (
        database().await,
        database().await,
        database().await,
        database().await,
    ) else {
        return;
    };
    let pool = source.pool();
    seed(pool).await;
    sqlx::query(
        "INSERT INTO gateway_onboarding_jobs (guild_id, shard_id, session_id, seq, occurred_at_ms)
         SELECT '1', 0, 'session', seq, 0 FROM generate_series(1, 3) seq",
    )
    .execute(pool)
    .await
    .unwrap();

    // Unused: both formats are safe, and restore leaves the sequences unused.
    let unused = ArchiveDirectory::new();
    let unused_path = unused.path("two-funnel-unused.ndjson.gz");
    dump(pool, &unused_path).await.unwrap();
    let unused_v21 = ArchiveDirectory::new();
    write_v21(&unused_path, &unused_v21);
    for archive in [&unused, &unused_v21] {
        let verdict = sequences_verdict(pool, archive).await;
        assert!(verdict.starts_with("PASS "), "{verdict}");
    }
    assert!(restore(fresh.pool(), &unused_path).await.unwrap().ok);
    assert_eq!(excluded_next(fresh.pool()).await, [1, 1, 1]);
    let verdict = music_verdict(fresh.pool(), &unused_v21).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");

    // The first use after a backup makes both archives stale.
    use_music_ids(pool, 4, 5).await;
    sqlx::query("DELETE FROM music_playlists")
        .execute(pool)
        .await
        .unwrap();
    for (archive, reason) in [
        (&unused, "> manifest 1"),
        (&unused_v21, "not in the backup"),
    ] {
        let verdict = sequences_verdict(pool, archive).await;
        assert!(verdict.starts_with("FAIL sequences: 2 of "), "{verdict}");
        for live in ["music_favorites.id (live 4", "music_playlists.id (live 5"] {
            assert!(verdict.contains(live), "{verdict}");
        }
        assert_eq!(verdict.matches(reason).count(), 2, "{verdict}");
    }

    // A new backup carries both positions, and no row or member value.
    let used = ArchiveDirectory::new();
    let used_path = used.path("two-funnel-used.ndjson.gz");
    let manifest = dump(pool, &used_path).await.unwrap();
    for (table, last) in [("music_favorites", 4), ("music_playlists", 5)] {
        let mark = manifest.sequence_mark(table, "id").unwrap();
        assert_eq!((mark.last_value, mark.is_called), (last, true), "{table}");
        assert!(manifest.tables.iter().all(|info| info.name != table));
        assert!(!inspect(&used_path).unwrap().buffers.contains_key(table));
    }
    let songs: Vec<String> = sqlx::query_scalar("SELECT recording_mbid::text FROM music_favorites")
        .fetch_all(pool)
        .await
        .unwrap();
    let text = archive_text(&used_path);
    assert!(songs.len() == 4 && songs.iter().all(|song| !text.contains(song)));
    let verdict = sequences_verdict(pool, &used).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");
    let used_v21 = ArchiveDirectory::new();
    let used_v21_path = write_v21(&used_path, &used_v21);

    forget_moderation_history(fresh.pool()).await;
    assert!(restore(fresh.pool(), &used_path).await.unwrap().ok);
    assert_eq!(excluded_next(fresh.pool()).await, [1, 5, 6]);
    assert!(restore(older.pool(), &used_v21_path).await.unwrap().ok);
    assert_eq!(excluded_next(older.pool()).await, [1, 1, 1]);
    // Nothing is allocated yet, but the ids below the restart are taken.
    let verdict = music_verdict(fresh.pool(), &used_v21).await;
    for live in ["music_favorites.id (live 4", "music_playlists.id (live 5"] {
        assert!(verdict.contains(live), "{verdict}");
    }
    let verdict = music_verdict(fresh.pool(), &used).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");

    // A target ahead of the archive keeps its own position.
    use_music_ids(ahead.pool(), 9, 2).await;
    assert!(restore(ahead.pool(), &used_path).await.unwrap().ok);
    assert_eq!(excluded_next(ahead.pool()).await, [1, 10, 6]);

    // In place, ids issued after the dump stay issued in either format.
    use_music_ids(pool, 1, 1).await;
    let verdict = sequences_verdict(pool, &used).await;
    assert!(verdict.contains("music_favorites.id (live 5 > manifest 4"));
    assert!(verdict.contains("music_playlists.id (live 6 > manifest 5"));
    for path in [&used_path, &used_v21_path, &unused_path] {
        forget_moderation_history(pool).await;
        assert!(restore(pool, path).await.unwrap().ok);
        assert_eq!(excluded_next(pool).await, [4, 6, 7]);
    }
    for (target, first) in [
        (pool, [6, 7]),
        (fresh.pool(), [5, 6]),
        (ahead.pool(), [10, 6]),
    ] {
        use_music_ids(target, 1, 1).await;
        let issued: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT id FROM music_favorites), (SELECT id FROM music_playlists)",
        )
        .fetch_one(target)
        .await
        .unwrap();
        assert_eq!([issued.0, issued.1], first);
    }
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_onboarding_jobs")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 3, "restore leaves the queue and its allocator alone");

    // A schema without playlists cannot hold the position, so it refuses.
    sqlx::raw_sql("DROP TABLE music_playlist_items, music_playlists")
        .execute(older.pool())
        .await
        .unwrap();
    forget_moderation_history(older.pool()).await;
    let refused = restore(older.pool(), &used_path).await.unwrap_err();
    assert!(refused.to_string().contains("music_playlists.id is absent"));
    assert!(restore(older.pool(), &used_v21_path).await.unwrap().ok);
    let refused = dump(older.pool(), &used.path("unmarked.ndjson.gz")).await;
    assert!(refused
        .unwrap_err()
        .to_string()
        .contains("music_playlists.id"));

    for db in [source, fresh, older, ahead] {
        db.close().await.unwrap();
    }
}

/// The backup login reads the positions of three sequences, but not their tables. Only
/// the readiness check also needs the gateway queue's sequence.
#[tokio::test]
async fn the_documented_grants_are_enough_for_backup_and_readiness() {
    let Some(source) = database().await else {
        return;
    };
    let pool = source.pool();
    let role = format!("{}_backup", source.name());
    let run = async |sql: String| sqlx::raw_sql(audited(sql)).execute(pool).await.unwrap();
    run(format!(
        "CREATE ROLE {role}; GRANT USAGE ON SCHEMA public TO {role};
         GRANT SELECT ON {}, _sqlx_migrations TO {role};
         GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO {role};
         REVOKE SELECT ON gateway_onboarding_jobs_id_seq FROM {role};",
        DUMP_TABLES.join(", ")
    ))
    .await;
    let options = pool.connect_options().as_ref().clone();
    let login = PgPool::connect_with(options.options([("role", &role)]))
        .await
        .unwrap();
    use_music_ids(pool, 4, 5).await;
    sqlx::query("SELECT setval('rollback_journal_id_seq', 6)")
        .execute(pool)
        .await
        .unwrap();

    let directory = ArchiveDirectory::new();
    let dumped = dump(&login, &directory.path("two-funnel-login.ndjson.gz")).await;
    let backup_only = sequences_verdict(&login, &directory).await;
    run(format!(
        "GRANT SELECT ON gateway_onboarding_jobs_id_seq TO {role}"
    ))
    .await;
    let covered = sequences_verdict(&login, &directory).await;
    use_music_ids(pool, 1, 1).await;
    let stale = sequences_verdict(&login, &directory).await;
    for sequence in ["music_playlists_id_seq", "rollback_journal_id_seq"] {
        run(format!("REVOKE SELECT ON {sequence} FROM {role}")).await;
        let refused_path = directory.path("refused.ndjson.gz");
        let refused = dump(&login, &refused_path).await.unwrap_err();
        assert!(refused.to_string().contains(sequence), "{refused}");
        assert!(!refused_path.exists());
        run(format!("GRANT SELECT ON {sequence} TO {role}")).await;
    }
    login.close().await;
    run(format!("DROP OWNED BY {role}; DROP ROLE {role}")).await;

    let manifest = dumped.unwrap();
    for (table, last) in [
        ("music_favorites", 4),
        ("music_playlists", 5),
        ("rollback_journal", 6),
    ] {
        assert_eq!(
            manifest.sequence_mark(table, "id").unwrap().last_value,
            last
        );
    }
    assert!(
        backup_only.starts_with("FAIL sequences: 1 of ")
            && backup_only.contains("no SELECT on public.gateway_onboarding_jobs_id_seq"),
        "{backup_only}"
    );
    assert!(covered.starts_with("PASS "), "{covered}");
    assert!(
        stale.contains("music_favorites.id (live 5 > manifest 4"),
        "{stale}"
    );
    source.close().await.unwrap();
}

#[tokio::test]
async fn readiness_probe_covers_both_migration_chains_and_detects_stale_settings_cas() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    let mut store = sqlx::migrate!("../store/migrations");
    store.dangerous_set_table_name("_two_bot_migrations");
    store.run(pool).await.unwrap();
    seed(pool).await;
    let saved = ArchiveDirectory::new();
    let path = saved.path("two-funnel-saved.ndjson.gz");
    dump(pool, &path).await.unwrap();
    let contents = inspect(&path).unwrap();
    let cas = ("guild_settings".to_owned(), "cas_version".to_owned());

    let mut live = live_sequences(&mut pool.acquire().await.unwrap()).await;
    let needs_mark = |table: &str, column: &str| {
        !EXCLUDED_TABLES.contains(&table) || ROWLESS_ALLOCATORS.contains(&(table, column))
    };
    for row in live.as_array_mut().unwrap() {
        if !needs_mark(
            row["table"].as_str().unwrap(),
            row["column"].as_str().unwrap(),
        ) {
            row["last_value"] = json!(1);
        }
    }
    let mut listed = allocators(&live);
    assert_eq!(listed.iter().filter(|key| **key == cas).count(), 1);
    listed.retain(|(table, column)| needs_mark(table, column));
    let marks = serde_json::to_value(&contents.manifest.sequence_marks).unwrap();
    assert_eq!(listed, allocators(&marks));
    let verdict = verdict_for(&live, &saved);
    assert!(verdict.starts_with("PASS "), "{verdict}");

    let mark: i64 = sqlx::query_scalar("SELECT last_value FROM guild_settings_cas_seq")
        .fetch_one(pool)
        .await
        .unwrap();
    let advanced: i64 = sqlx::query_scalar("SELECT nextval('guild_settings_cas_seq')")
        .fetch_one(pool)
        .await
        .unwrap();
    let verdict = sequences_verdict(pool, &saved).await;
    let total = allocators(&live).len();
    assert_eq!(
        verdict,
        format!(
            "FAIL sequences: 1 of {total} live sequences not covered: guild_settings.cas_version \
             (live {advanced} < manifest {mark}, would rewind, take a new backup)"
        )
    );

    let renewed = ArchiveDirectory::new();
    let path = renewed.path("two-funnel-renewed.ndjson.gz");
    dump(pool, &path).await.unwrap();
    let verdict = sequences_verdict(pool, &renewed).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");

    let mut unmarked = inspect(&path).unwrap();
    unmarked
        .manifest
        .sequence_marks
        .retain(|mark| mark.column != "cas_version");
    let markless = ArchiveDirectory::new();
    write_archive(&markless.path("two-funnel-markless.ndjson.gz"), &unmarked);
    let verdict = sequences_verdict(pool, &markless).await;
    assert!(
        verdict.ends_with(": guild_settings.cas_version (no manifest high-water)"),
        "{verdict}"
    );

    // Roles belong to the whole server, so this one never leaves its transaction.
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(
        "CREATE ROLE readiness_probe_reader;
         GRANT SELECT ON ALL TABLES IN SCHEMA public TO readiness_probe_reader;
         GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO readiness_probe_reader;
         REVOKE ALL ON SEQUENCE guild_settings_cas_seq FROM readiness_probe_reader;
         SET LOCAL ROLE readiness_probe_reader;",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let unreadable = live_sequences(&mut tx).await;
    tx.rollback().await.unwrap();
    let verdict = verdict_for(&unreadable, &renewed);
    assert!(
        verdict
            .ends_with(": guild_settings.cas_version (no SELECT on public.guild_settings_cas_seq)"),
        "{verdict}"
    );

    // Before migration 0334 neither the column nor its sequence existed.
    sqlx::raw_sql(
        "ALTER TABLE guild_settings DROP COLUMN cas_version; DROP SEQUENCE guild_settings_cas_seq;",
    )
    .execute(pool)
    .await
    .unwrap();
    let older = ArchiveDirectory::new();
    dump(pool, &older.path("two-funnel-older.ndjson.gz"))
        .await
        .unwrap();
    let live = live_sequences(&mut pool.acquire().await.unwrap()).await;
    assert!(!allocators(&live).contains(&cas));
    let verdict = verdict_for(&live, &older);
    assert!(verdict.starts_with("PASS "), "{verdict}");

    db.close().await.unwrap();
}

#[tokio::test]
async fn migrated_tables_are_explicitly_classified_and_catalog_fks_are_parent_first() {
    let Some(db) = database().await else {
        return;
    };
    let actual: BTreeSet<String> = actual_tables(db.pool()).await.into_iter().collect();
    let covered: BTreeSet<&str> = DUMP_TABLES.iter().copied().collect();
    let excluded: BTreeSet<&str> = EXCLUDED_TABLES.iter().copied().collect();
    let optional: BTreeSet<&str> = OPTIONAL_LEGACY_TABLES.iter().copied().collect();
    assert_eq!(
        covered.len(),
        DUMP_TABLES.len(),
        "no duplicate covered names"
    );
    assert_eq!(
        excluded.len(),
        EXCLUDED_TABLES.len(),
        "no duplicate exclusions"
    );
    assert_eq!(
        optional.len(),
        OPTIONAL_LEGACY_TABLES.len(),
        "no duplicate legacy names"
    );
    assert!(
        covered.is_disjoint(&excluded),
        "classification must be unambiguous"
    );
    assert!(
        optional.is_subset(&covered),
        "only covered tables may be optional"
    );
    for table in &actual {
        assert!(
            covered.contains(table.as_str()) || excluded.contains(table.as_str()),
            "migrated table {table} is neither DUMP_TABLES nor EXCLUDED_TABLES"
        );
    }
    let store_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../store/migrations");
    let output = store_inventory_command()
        .arg(store_dir)
        .args(DUMP_TABLES.iter().chain(EXCLUDED_TABLES.iter()).copied())
        .output()
        .expect("run store inventory");
    assert!(
        output.status.success(),
        "store inventory failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inventory: Value = serde_json::from_slice(&output.stdout).expect("store inventory JSON");
    assert_eq!(
        inventory["transaction_local"],
        json!([{
            "migration": "0463_admin_api_token_authority.sql",
            "table": "admin_api_token_authority_contract"
        }]),
        "explicit reference accounting must not disappear or expand"
    );
    let store_tables: BTreeSet<String> = inventory["tables"]
        .as_array()
        .expect("persistent store tables")
        .iter()
        .map(|table| table.as_str().expect("table name").to_owned())
        .collect();
    assert!(
        store_tables.contains("rollback_journal") && store_tables.contains("rollback_watermarks"),
        "store-chain scan must see the journal tables: {store_tables:?}"
    );
    for table in &store_tables {
        assert!(
            covered.contains(table.as_str()) || excluded.contains(table.as_str()),
            "store-chain table {table} is neither DUMP_TABLES nor EXCLUDED_TABLES"
        );
    }
    // The store runner's bookkeeping table has no CREATE TABLE statement
    // (sqlx creates it at runtime under TABLE_NAME): pin its ledger
    // classification directly, beside _sqlx_migrations.
    assert!(
        excluded.contains("_two_bot_migrations"),
        "store migration ledger must be excluded beside _sqlx_migrations"
    );
    for table in &optional {
        assert!(
            !actual.contains(*table),
            "migrated legacy table {table} must become nonoptional"
        );
    }
    for table in covered.difference(&optional) {
        assert!(
            actual.contains(*table),
            "nonoptional covered table {table} is not migrated"
        );
    }
    for &(table, column) in DESTINATION_OWNED_COLUMNS {
        assert!(covered.contains(table), "{table}.{column} must be covered");
        let migrated: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2)",
        )
        .bind(table)
        .bind(column)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(
            migrated,
            "destination-owned {table}.{column} is not migrated"
        );
    }
    let standalone: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'S' AND n.nspname = current_schema() \
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass \
             AND d.objid = c.oid AND d.deptype IN ('a', 'i')) \
         ORDER BY c.relname::text COLLATE \"C\"",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        standalone,
        vec!["guild_settings_cas_seq", "guild_settings_version_seq"],
        "a new standalone sequence needs an explicit restore decision"
    );
    let fks: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT constraint_row.conname::text, child.relname::text, parent.relname::text, constraint_row.convalidated \
         FROM pg_constraint constraint_row JOIN pg_class child ON child.oid = constraint_row.conrelid \
         JOIN pg_class parent ON parent.oid = constraint_row.confrelid \
         JOIN pg_namespace n ON n.oid = child.relnamespace \
         WHERE constraint_row.contype = 'f' AND n.nspname = current_schema() \
         ORDER BY child.relname::text, constraint_row.conname::text",
    ).fetch_all(db.pool()).await.unwrap();
    assert!(
        !fks.is_empty(),
        "real migration FK chains must be exercised"
    );
    for (constraint, child, parent, validated) in fks {
        assert!(validated, "{constraint} must remain validated");
        if covered.contains(child.as_str()) {
            let parent_index = DUMP_TABLES
                .iter()
                .position(|table| *table == parent)
                .expect("covered child must not depend on excluded parent");
            let child_index = DUMP_TABLES
                .iter()
                .position(|table| *table == child)
                .unwrap();
            assert!(
                parent_index < child_index,
                "FK {constraint}: {parent} must precede {child}"
            );
        }
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn every_migrated_row_roundtrips_with_reversed_manifest_and_all_sequence_defaults() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    seed_voice_heat(pool).await;
    forget_voice_authority_migration(pool).await;
    let control_fields_before = voice_control_fields(pool).await;
    let tables = covered_tables(pool).await;
    let before = snapshot(pool, &tables).await;
    let ledgers = [
        "_sqlx_migrations".to_owned(),
        "_two_bot_migrations".to_owned(),
        "schema_migrations".to_owned(),
    ];
    let guard_before = triggers(pool).await;
    assert_restore_triggers(&guard_before);
    assert_guards_work(pool).await;
    let directory = ArchiveDirectory::new();
    let original = directory.path("complete.ndjson.gz");
    let live_guild = Id(42_u64.try_into().unwrap());
    watermark::reserve(pool, live_guild, 0, 1).await.unwrap();
    let manifest = dump(pool, &original).await.unwrap();
    assert_eq!(manifest.events_sequence, 107);
    assert_eq!(
        manifest.schema_migrations,
        vec!["legacy-ledger-diagnostic", "target-ledger"]
    );
    assert!(
        !manifest.cutover_migrations.is_empty() && !manifest.applied_cutover(469),
        "the simulated pre-0469 source records pre-0469 cutover evidence"
    );
    let contents = inspect(&original).unwrap();
    assert_archive_matches(&contents, &before);
    assert!(contents
        .manifest
        .tables
        .iter()
        .all(|table| !EXCLUDED_TABLES.contains(&table.name.as_str())));

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    watermark::reserve(pool, live_guild, 0, 2).await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (id TEXT PRIMARY KEY); \
         INSERT INTO schema_migrations VALUES ('destination-ledger-only'); \
         CREATE TABLE _two_bot_migrations (version bigint PRIMARY KEY, checksum bytea); \
         INSERT INTO _two_bot_migrations VALUES (1, decode('ab', 'hex')); \
         ALTER TABLE members ADD COLUMN backup_identity BIGINT GENERATED ALWAYS AS IDENTITY \
             (START WITH 17 INCREMENT BY 3) UNIQUE;",
    )
    .execute(pool)
    .await
    .unwrap();
    let ledger_before = snapshot(pool, &ledgers).await;
    dirty_target(pool).await;
    seed_backfill_projection(pool).await;
    sqlx::raw_sql(
        "CREATE TABLE heat_dependency (h timestamptz REFERENCES voice_heat_hours);
         INSERT INTO heat_dependency SELECT hour_start_utc FROM voice_heat_hours;",
    )
    .execute(pool)
    .await
    .unwrap();
    let heat_tables = ["voice_heat_hours".to_owned(), "heat_dependency".to_owned()];
    let heat_before = snapshot(pool, &heat_tables).await;
    match restore(pool, &original).await.unwrap_err() {
        DbDumpError::Db(error) => assert_sqlstate(&error, "0A000"),
        other => panic!("restore must not cascade into foreign tables: {other}"),
    }
    assert_eq!(snapshot(pool, &heat_tables).await, heat_before);
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    sqlx::query("DROP TABLE heat_dependency")
        .execute(pool)
        .await
        .unwrap();
    let cas_before = next_cas_token(pool).await;
    let report = restore(pool, &original).await.unwrap();
    let counts: i64 = sqlx::query_scalar("SELECT count(*) FROM backfill_metadata_daily_counts")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(counts, 0);
    let surviving: Vec<String> = sqlx::query_scalar("SELECT family FROM backfill_cursors")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(surviving, ["history"]);
    assert_eq!(watermark::read(pool, live_guild).await.unwrap(), 2);
    assert!(report.ok);
    assert!(report.dropped_columns.is_empty());
    assert!(
        report.initialized_tables.is_empty(),
        "v4 restores archived singleton exactly"
    );
    assert!(!report.missing_member_ban_ownership);
    assert_eq!(
        report.quarantined_unbans, 0,
        "terminal expiries stay terminal"
    );
    assert_eq!(report.translated_voice_command_roles, 0);
    assert_eq!(report.translated_voice_command_role_members, 0);
    assert_eq!(report.translated_voice_creation_gates, 3);
    assert_eq!(report.voice_access_controls_added, 2);
    let command_roles: Vec<(String, String)> = sqlx::query_as(
        "SELECT guild_id, command_roles::text FROM voice_access_controls \
         ORDER BY guild_id COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let command_roles: Vec<(String, Value)> = command_roles
        .into_iter()
        .map(|(guild, roles)| (guild, serde_json::from_str(&roles).unwrap()))
        .collect();
    assert_eq!(
        command_roles,
        vec![
            (
                "100000000000000001".to_owned(),
                json!({"kick": ["100000000000000041", "100000000000000042"],
                       "template": []}),
            ),
            ("100000000000000002".to_owned(), json!({})),
            ("100000000000000003".to_owned(), json!({})),
            ("100000000000000004".to_owned(), json!({})),
        ],
        "v24 omits retired legacy voice command role tables"
    );
    let control_fields_after = voice_control_fields(pool).await;
    assert_eq!(
        control_fields_after[0], control_fields_before[0],
        "guild ...001's enforced gates were already tighter than the legacy row"
    );
    assert_eq!(
        control_fields_after,
        vec![
            (
                "100000000000000001".to_owned(),
                false,
                Some("100000000000000040".to_owned()),
            ),
            (
                "100000000000000002".to_owned(),
                false,
                Some("100000000000000045".to_owned()),
            ),
            (
                "100000000000000003".to_owned(),
                true,
                Some("100000000000000046".to_owned()),
            ),
            ("100000000000000004".to_owned(), false, None),
        ],
        "0470 replay merges the legacy creation switch and command role, tighten only"
    );
    let mirror_fields: Vec<(String, bool, Option<String>)> = sqlx::query_as(
        "SELECT guild_id, creation_enabled, command_role_id FROM voice_guild_settings \
         ORDER BY guild_id COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        mirror_fields, control_fields_after,
        "the replay syncs the legacy mirror columns to the enforced values"
    );
    let gate_controls = |guild: &str| AccessControls {
        room_creation_enabled: control_fields_after
            .iter()
            .find(|(g, ..)| g == guild)
            .unwrap()
            .1,
        required_role: control_fields_after
            .iter()
            .find(|(g, ..)| g == guild)
            .unwrap()
            .2
            .as_deref()
            .map(|id| id.parse().unwrap()),
        command_roles: command_roles
            .iter()
            .find(|(g, _)| g == guild)
            .unwrap()
            .1
            .as_object()
            .unwrap()
            .iter()
            .map(|(command, ids)| {
                (
                    command.clone(),
                    ids.as_array()
                        .unwrap()
                        .iter()
                        .map(|id| id.as_str().unwrap().parse::<u64>().unwrap())
                        .collect(),
                )
            })
            .collect(),
    };
    let member = |roles: &[u64]| AccessMember {
        is_admin: false,
        roles: roles.to_vec(),
    };
    let roleless = member(&[]);
    let enforced = gate_controls("100000000000000001");
    assert!(
        !may_create_room(&enforced),
        "guild ...001's enforced creation switch stays off"
    );
    assert_eq!(
        may_use_command(&enforced, &member(&[100_000_000_000_000_040]), "create"),
        AccessDecision::Allow,
        "holders of guild ...001's enforced role pass the gate"
    );
    assert_eq!(
        may_use_command(&enforced, &member(&[100_000_000_000_000_043]), "create"),
        AccessDecision::Deny(AccessDenyReason::RequiredRole),
        "guild ...001's displaced legacy role is not let back in"
    );
    assert_eq!(
        may_use_command(&enforced, &member(&[100_000_000_000_000_040]), "limit"),
        AccessDecision::Allow,
        "v24 archive carries no legacy limit restriction"
    );
    let merged = gate_controls("100000000000000002");
    assert!(
        !may_create_room(&merged),
        "the imported creation switch is off after restore"
    );
    assert_eq!(
        may_use_command(&merged, &roleless, "create"),
        AccessDecision::Deny(AccessDenyReason::RequiredRole),
        "the imported command role gates after restore"
    );
    assert_eq!(
        may_use_command(&merged, &member(&[100_000_000_000_000_045]), "create"),
        AccessDecision::Allow,
        "holders of the imported role still pass the gate"
    );
    let inserted = gate_controls("100000000000000003");
    assert!(
        may_create_room(&inserted),
        "guild ...003 created no legacy switch, so creation stays on"
    );
    assert_eq!(
        may_use_command(&inserted, &roleless, "private"),
        AccessDecision::Deny(AccessDenyReason::RequiredRole),
        "the imported role gates before the per-command restriction"
    );
    assert_eq!(
        may_use_command(&inserted, &member(&[100_000_000_000_000_044]), "private"),
        AccessDecision::Deny(AccessDenyReason::RequiredRole),
        "the per-command role alone does not clear the imported role gate"
    );
    assert_eq!(
        may_use_command(&inserted, &member(&[100_000_000_000_000_046]), "private"),
        AccessDecision::Allow,
        "v24 archive carries no legacy private restriction"
    );
    assert_eq!(
        may_use_command(
            &inserted,
            &member(&[100_000_000_000_000_044, 100_000_000_000_000_046]),
            "private",
        ),
        AccessDecision::Allow,
        "holders of both roles pass both gates"
    );
    let switched_off = gate_controls("100000000000000004");
    assert!(
        !may_create_room(&switched_off),
        "guild ...004's inserted row carries the imported creation switch"
    );
    assert_eq!(
        may_use_command(&switched_off, &roleless, "limit"),
        AccessDecision::Allow,
        "the creation switch is not a command gate"
    );
    for legacy in ["voice_command_roles", "voice_command_role_members"] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(legacy)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "the replay empties legacy {legacy}");
    }
    let restored_snapshot = snapshot(pool, &tables).await;
    for (table, expected) in &before {
        if [
            "voice_access_controls",
            "voice_command_roles",
            "voice_command_role_members",
            "voice_guild_settings",
        ]
        .contains(&table.as_str())
        {
            continue;
        }
        assert_eq!(
            &restored_snapshot[table], expected,
            "{table} round-trips exactly"
        );
    }
    let before = restored_snapshot;
    assert_fresh_cas_tokens(pool, cas_before).await;
    assert_eq!(triggers(pool).await, guard_before);
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    let cooldowns: i64 = sqlx::query_scalar("SELECT count(*) FROM xp_cooldowns")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(cooldowns, 0, "excluded throttles are not replayed");
    assert_voice_heat_cleared(pool).await;
    assert_guards_work(pool).await;

    let mut reversed = copy_contents(&contents);
    reversed.manifest.tables.reverse();
    let reversed_path = directory.path("reversed.ndjson.gz");
    write_archive(&reversed_path, &reversed);
    let refused = restore(pool, &reversed_path)
        .await
        .expect_err("restored moderation history now fences the target");
    assert!(
        refused
            .to_string()
            .contains("destination moderation history exists"),
        "{refused}"
    );
    assert_eq!(
        snapshot(pool, &tables).await,
        before,
        "refusal changes nothing"
    );
    let mut floors = BTreeMap::new();
    for (revision_mode, audit_mode) in [("O", "O"), ("A", "R"), ("R", "D"), ("D", "A")] {
        set_guard_modes(pool, revision_mode, audit_mode).await;
        let modes_before = triggers(pool).await;
        dirty_target(pool).await;
        forget_moderation_history(pool).await;
        floors.extend(allocation_floors(pool, &reversed.manifest.sequence_marks).await);
        let cas_before = next_cas_token(pool).await;
        let report = restore(pool, &reversed_path)
            .await
            .expect("restore must ignore manifest and row block order");
        assert!(report.ok);
        assert_eq!(report.translated_voice_command_roles, 0);
        assert_eq!(report.translated_voice_command_role_members, 0);
        assert_eq!(report.translated_voice_creation_gates, 3);
        assert_eq!(report.voice_access_controls_added, 2);
        assert!(report.dropped_columns.is_empty());
        assert!(report.initialized_tables.is_empty());
        assert_eq!(
            snapshot(pool, &tables).await,
            before,
            "reversed complete rows: {revision_mode}/{audit_mode}"
        );
        assert_voice_heat_cleared(pool).await;
        assert_fresh_cas_tokens(pool, cas_before).await;
        assert_eq!(
            triggers(pool).await,
            modes_before,
            "restore original trigger modes and definitions"
        );
    }
    set_guard_modes(pool, "O", "O").await;
    assert_guards_work(pool).await;
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    let allocations = allocate_owned_sequences(pool, false, &floors).await;
    assert!(
        allocations[&("members".into(), "backup_identity".into())].0 > 316,
        "the target's own high-water survives restore"
    );
    assert_default_inserts(pool, &allocations).await;
    let allocated_version: i64 = sqlx::query_scalar("SELECT nextval('guild_settings_version_seq')")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        allocated_version, 84,
        "standalone settings version resumes beyond restored max"
    );
    let inserted_version: i64 = sqlx::query_scalar("INSERT INTO guild_settings (guild_id, key, value, version, updated_by) VALUES ('100000000000000001', 'TWO_BACKUP_TEST', 'true', nextval('guild_settings_version_seq'), 'post-restore') RETURNING version").fetch_one(pool).await.unwrap();
    assert_eq!(inserted_version, 85);
    for statement in [
        "INSERT INTO internal_nonces SELECT * FROM internal_nonces WHERE nonce_hash = repeat('a', 64)",
        "INSERT INTO internal_clock_high_water SELECT * FROM internal_clock_high_water",
        "INSERT INTO internal_discord_events SELECT * FROM internal_discord_events WHERE event_hash = repeat('3', 64)",
        "INSERT INTO internal_idempotency (caller_hash, key_hash, action, payload_hash, state) VALUES (repeat('b', 64), repeat('c', 64), 'role.assign', repeat('d', 64), 'in_flight')",
        "INSERT INTO feed_deliveries SELECT * FROM feed_deliveries WHERE item_key = 'backup:item:pending'",
        "INSERT INTO self_role_panel_claims SELECT * FROM self_role_panel_claims",
        "INSERT INTO automod_delivery_claims SELECT * FROM automod_delivery_claims",
    ] {
        assert_sqlstate(&sqlx::query(audited(statement.to_owned())).execute(pool).await.unwrap_err(), "23505");
    }
    target.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn historical_contract_archive_preserves_installed_capability_and_restores_guild() {
    let Some(source) = database().await else {
        return;
    };
    sqlx::raw_sql(
        "UPDATE web_contract_meta
         SET guild_id = '100000000000000001', web_hides_synced_at = now(),
             support_hides_confirmed_at = now(), purged_guild_ids = '{100000000000000008}';
         INSERT INTO guild_counters (guild_id, human_member_count, human_member_count_at)
         VALUES ('100000000000000001', 42, '2025-01-01T00:00:00Z');
         INSERT INTO leaderboard_hides (guild_id, member_id) VALUES ('100000000000000001', '7');",
    )
    .execute(source.pool())
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let current = directory.path("contract-v18.ndjson.gz");
    dump(source.pool(), &current).await.unwrap();
    let contents = inspect(&current).unwrap();
    assert_eq!(
        contents.buffers["web_contract_meta"][0]["contract_version"],
        json!("1.0")
    );
    let mut historical = copy_contents(&contents);
    historical.manifest.version = 15;
    let manifest = &mut historical.manifest;
    for name in std::iter::once("event_instance_windows").chain(ATTENDANCE_TABLES) {
        manifest.tables.retain(|table| table.name != name);
        manifest.sequence_marks.retain(|mark| mark.table != name);
        historical.buffers.remove(name);
    }
    // Before 0511 the hides had another table name and no source.
    let retired = "member_leaderboard_opt_outs";
    let hides = manifest
        .tables
        .iter_mut()
        .find(|table| table.name == "leaderboard_hides")
        .unwrap();
    hides.name = retired.to_owned();
    assert_eq!(hides.columns.pop().as_deref(), Some("source"));
    hides.column_types.pop();
    let mut rows = historical.buffers.remove("leaderboard_hides").unwrap();
    rows[0].remove("source");
    historical.buffers.insert(retired.to_owned(), rows);
    historical.rows = historical.manifest.tables.iter().map(|t| t.count).sum();
    let old = directory.path("contract-v15.ndjson.gz");
    write_archive(&old, &historical);

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (id TEXT PRIMARY KEY);
         INSERT INTO schema_migrations VALUES ('destination-ledger-only');
         UPDATE web_contract_meta SET contract_version = '2.0';
         ALTER TABLE voice_heat_hours RENAME TO displaced_voice_heat_hours;",
    )
    .execute(pool)
    .await
    .unwrap();
    let ledgers = [
        "_sqlx_migrations".to_owned(),
        "schema_migrations".to_owned(),
    ];
    let ledger_before = snapshot(pool, &ledgers).await;
    let meta_view = "SELECT contract_version, guild_id FROM web_v1.contract_meta";
    let raw_guild = "SELECT guild_id FROM web_contract_meta";
    let guild_count =
        "SELECT human_member_count FROM guild_counters WHERE guild_id = '100000000000000001'";

    assert!(restore(pool, &old).await.unwrap().ok);
    let unpublished: String = sqlx::query_scalar("SELECT contract_version FROM web_contract_meta")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(unpublished, "1.0");
    sqlx::query("ALTER TABLE displaced_voice_heat_hours RENAME TO voice_heat_hours")
        .execute(pool)
        .await
        .unwrap();
    two_bot_core::apply_web_contract(pool).await.unwrap();
    for (path, installed) in [
        (&old, two_bot_core::WEB_CONTRACT_VERSION),
        (&old, "2.0"),
        (&current, two_bot_core::WEB_CONTRACT_VERSION),
        (&current, "2.0"),
    ] {
        sqlx::query(
            "INSERT INTO voice_heat_hours
             SELECT h, 3, 6, h + interval '10 minutes'
             FROM (SELECT (date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')
                   - interval '1 hour' AS h) latest",
        )
        .execute(pool)
        .await
        .unwrap();
        let populated: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM web_v1.voice_heat WHERE avg_in_voice IS NOT NULL",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(populated, 1);
        // The target purged 08 again after the archive was made, though the archive
        // lists it from an earlier purge, purged 09, and is waiting to purge 10.
        sqlx::query(
            "UPDATE web_contract_meta SET contract_version = $1, guild_id = 'destination',
                 web_hides_synced_at = now(), support_hides_confirmed_at = now(),
                 purged_guild_ids = '{100000000000000008,100000000000000009}'",
        )
        .bind(installed)
        .execute(pool)
        .await
        .unwrap();
        sqlx::raw_sql(
            "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
             VALUES ('100000000000000010', '2026-01-01T00:00:00Z')
             ON CONFLICT (guild_id) DO UPDATE SET enqueued_at = EXCLUDED.enqueued_at",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE guild_counters SET human_member_count = 99")
            .execute(pool)
            .await
            .unwrap();
        let report = restore(pool, path).await.unwrap();
        assert!(report.ok);
        assert!(!report.initialized_tables.contains_key("web_contract_meta"));
        let gap_cells: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM web_v1.voice_heat WHERE avg_in_voice IS NULL
             AND coverage = 0 AND measured_through IS NULL AND source = 'insufficient'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(gap_cells, 168);
        let meta: (String, Option<String>) =
            sqlx::query_as(meta_view).fetch_one(pool).await.unwrap();
        assert_eq!(
            meta,
            (installed.to_owned(), Some("100000000000000001".to_owned()))
        );
        let stored_guild: String = sqlx::query_scalar(raw_guild).fetch_one(pool).await.unwrap();
        assert_eq!(stored_guild, "100000000000000001");
        let known: bool = sqlx::query_scalar(
            "SELECT web_hides_synced_at IS NOT NULL OR support_hides_confirmed_at IS NOT NULL
             FROM web_contract_meta",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(
            !known,
            "boards withhold until the website sends its list and staff confirm again"
        );
        let purged: Vec<String> =
            sqlx::query_scalar("SELECT purged_guild_ids FROM web_contract_meta")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(
            purged,
            ["100000000000000008", "100000000000000009"],
            "rows from before a guild purge do not undo it"
        );
        let queued: Vec<(String, bool)> = sqlx::query_as(
            "SELECT guild_id, enqueued_at = '2026-01-01T00:00:00Z'
             FROM retention_guild_purge_queue ORDER BY guild_id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            (queued, report.queued_guild_purges),
            (
                vec![
                    ("100000000000000008".to_owned(), false),
                    ("100000000000000009".to_owned(), false),
                    ("100000000000000010".to_owned(), true),
                ],
                3
            ),
            "every purge the target knows is queued again, listed in the archive or not, \
             and a waiting purge keeps its time"
        );
        let hides: Vec<(String, String)> =
            sqlx::query_as("SELECT member_id, source FROM leaderboard_hides")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(hides, [("7".to_owned(), "discord".to_owned())]);
        assert_eq!(
            sqlx::query_scalar::<_, i32>(guild_count)
                .fetch_one(pool)
                .await
                .unwrap(),
            42
        );
        two_bot_core::apply_web_contract(pool).await.unwrap();
        let reapplied: (String, Option<String>) =
            sqlx::query_as(meta_view).fetch_one(pool).await.unwrap();
        assert_eq!(reapplied, meta);
        assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    }

    let mut broken = copy_contents(&contents);
    broken.buffers.get_mut("web_contract_meta").unwrap()[0]
        .insert("contract_version".to_owned(), Value::Null);
    let bad = directory.path("invalid-contract.ndjson.gz");
    write_archive(&bad, &broken);
    sqlx::raw_sql(
        "UPDATE web_contract_meta SET guild_id = 'before-failure';
         UPDATE guild_counters SET human_member_count = 99;",
    )
    .execute(pool)
    .await
    .unwrap();
    let data = ["web_contract_meta".to_owned(), "guild_counters".to_owned()];
    let before = snapshot(pool, &data).await;
    match restore(pool, &bad).await.unwrap_err() {
        DbDumpError::Db(error) => assert_sqlstate(&error, "23502"),
        error => panic!("expected a database constraint error, got {error}"),
    }
    assert_eq!(snapshot(pool, &data).await, before);
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);

    for version in [DUMP_VERSION, 3] {
        let mut empty = copy_contents(&contents);
        empty.manifest.version = version;
        assert!(empty.buffers.remove("web_contract_meta").is_some());
        if version == 3 {
            empty.manifest.sequence_marks.clear();
            let original_tables = &DUMP_TABLES[..22];
            empty
                .manifest
                .tables
                .retain(|t| original_tables.contains(&t.name.as_str()));
            empty
                .buffers
                .retain(|name, _| original_tables.contains(&name.as_str()));
        } else {
            empty
                .manifest
                .tables
                .iter_mut()
                .find(|t| t.name == "web_contract_meta")
                .unwrap()
                .count = 0;
        }
        empty.rows = empty.manifest.tables.iter().map(|t| t.count).sum();
        let path = directory.path(&format!("empty-contract-v{version}.ndjson.gz"));
        write_archive(&path, &empty);
        sqlx::query("UPDATE web_contract_meta SET guild_id = 'destination'")
            .execute(pool)
            .await
            .unwrap();
        let report = restore(pool, &path).await.unwrap();
        assert!(report.ok, "preserved capability baseline must be counted");
        assert_eq!(report.initialized_tables["web_contract_meta"], 1);
        assert_eq!(report.expected_count("web_contract_meta"), 1);
        assert_eq!(report.restored["web_contract_meta"], 1);
        let stored_guild: Option<String> =
            sqlx::query_scalar(raw_guild).fetch_one(pool).await.unwrap();
        assert_eq!(stored_guild, None, "never retain the destination guild_id");
        let meta: (String, Option<String>) =
            sqlx::query_as(meta_view).fetch_one(pool).await.unwrap();
        let inferred_guild = (version == DUMP_VERSION).then(|| "100000000000000001".to_owned());
        assert_eq!(meta, ("2.0".to_owned(), inferred_guild));
        assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    }

    sqlx::raw_sql(
        "DELETE FROM web_contract_meta WHERE singleton;
         INSERT INTO guild_counters (guild_id, human_member_count, human_member_count_at)
         VALUES ('100000000000000001', 99, '2025-01-01T00:00:00Z');",
    )
    .execute(pool)
    .await
    .unwrap();
    let meta: Option<(String, Option<String>)> = sqlx::query_as(meta_view)
        .fetch_optional(pool)
        .await
        .unwrap();
    assert_eq!(meta, None, "the installed view has no metadata row");
    let before = snapshot(pool, &data).await;
    let error = restore(pool, &current).await.unwrap_err();
    assert!(
        matches!(&error, DbDumpError::Refused(reason) if reason.contains("destination web contract metadata is missing")),
        "{error}"
    );
    assert_eq!(snapshot(pool, &data).await, before);
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);

    source.close().await.unwrap();
    target.close().await.unwrap();
}

#[tokio::test]
async fn restore_refuses_an_archive_with_suppressed_event_store_captures() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut contents = current_archive(pool, &directory).await;
    contents.buffers.get_mut("event_store").unwrap()[0].extend([
        ("guild_id".to_owned(), json!("100000000000000001")),
        ("user_id".to_owned(), json!("100000000000000005")),
        ("event_type".to_owned(), json!("MESSAGE_CREATE")),
    ]);
    let path = directory.path("suppressed-capture.ndjson.gz");
    write_archive(&path, &contents);
    forget_moderation_history(pool).await;
    let covered = ["event_store".to_owned(), "privacy_opt_outs".to_owned()];
    let before = snapshot(pool, &covered).await;
    assert!(matches!(
        restore(pool, &path).await,
        Err(DbDumpError::Refused(reason)) if reason.contains("suppressed members")
    ));
    assert_eq!(snapshot(pool, &covered).await, before);
    db.close().await.unwrap();
}

#[tokio::test]
async fn restore_sql_failures_and_late_sequence_exhaustion_roll_back_data_guards_and_sequences() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let source = directory.path("source.ndjson.gz");
    let playlist_ids = "SELECT setval('music_playlists_id_seq', $1)";
    sqlx::query(playlist_ids)
        .bind(40_i64)
        .execute(pool)
        .await
        .unwrap();
    dump(pool, &source).await.unwrap();
    sqlx::query(playlist_ids)
        .bind(2_i64)
        .execute(pool)
        .await
        .unwrap();
    let contents = inspect(&source).unwrap();
    let mut bad_check = copy_contents(&contents);
    bad_check
        .buffers
        .get_mut("internal_discord_events")
        .unwrap()[0]
        .insert("event_hash".into(), json!("not-a-valid-digest"));
    let bad_check_path = directory.path("valid-envelope-bad-check.ndjson.gz");
    write_archive(&bad_check_path, &bad_check);
    let mut bad_fk = copy_contents(&contents);
    bad_fk.buffers.get_mut("internal_action_log").unwrap()[0]
        .insert("intent_id".into(), json!("123456789"));
    let bad_fk_path = directory.path("valid-envelope-bad-fk.ndjson.gz");
    write_archive(&bad_fk_path, &bad_fk);
    dirty_target(pool).await;
    forget_moderation_history(pool).await;
    for sequence in owned_sequences(pool).await {
        sqlx::query("SELECT nextval($1::regclass)")
            .bind(sequence.name)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("SELECT setval('guild_settings_version_seq', 777, TRUE)")
        .execute(pool)
        .await
        .unwrap();
    let tables = actual_tables(pool).await;
    for (revision_mode, audit_mode) in [("O", "O"), ("A", "R"), ("R", "D"), ("D", "A")] {
        set_guard_modes(pool, revision_mode, audit_mode).await;
        for (archive, code) in [(&bad_check_path, "23514"), (&bad_fk_path, "23503")] {
            let before = snapshot(pool, &tables).await;
            assert_eq!(before["voice_heat_hours"].rows.len(), 1);
            let guards = triggers(pool).await;
            let sequences = sequence_snapshot(pool).await;
            let tokens = cas_tokens(pool).await;
            let cas_before = next_cas_token(pool).await;
            let error = restore(pool, archive)
                .await
                .expect_err("valid envelope must reach SQL and fail on the original constraint");
            match error {
                DbDumpError::Db(ref error) => assert_sqlstate(error, code),
                other => panic!("expected database constraint error {code}, got {other}"),
            }
            assert_eq!(
                snapshot(pool, &tables).await,
                before,
                "rollback every table including cooldowns/ledgers"
            );
            assert_eq!(
                triggers(pool).await,
                guards,
                "rollback trigger modes/definitions: {revision_mode}/{audit_mode}"
            );
            assert_eq!(
                sequence_snapshot(pool).await,
                sequences,
                "rollback sequence restarts"
            );
            assert_eq!(cas_tokens(pool).await, tokens, "rollback keeps CAS tokens");
            assert!(
                next_cas_token(pool).await <= cas_before,
                "CAS allocation never moves back up"
            );
        }
    }
    set_guard_modes(pool, "O", "O").await;
    assert_guards_work(pool).await;

    // A refusal in the settings-version reset comes after all INSERTs, guard
    // re-enabling and most owned-sequence resets. It catches nontransactional setval
    // regressions that an earlier constraint error cannot exercise.
    sqlx::query("SELECT setval('guild_settings_version_seq', 7, TRUE)")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("ALTER SEQUENCE guild_settings_version_seq MAXVALUE 83")
        .execute(pool)
        .await
        .unwrap();
    let before = snapshot(pool, &tables).await;
    let guards = triggers(pool).await;
    let sequences = sequence_snapshot(pool).await;
    let tokens = cas_tokens(pool).await;
    let cas_before = next_cas_token(pool).await;
    let error = restore(pool, &source)
        .await
        .expect_err("restored max version 83 exhausts target MAXVALUE 83");
    assert!(matches!(error, DbDumpError::Refused(_)), "{error}");
    assert!(error.to_string().contains("exhausted"), "{error}");
    assert_eq!(snapshot(pool, &tables).await, before);
    assert_eq!(triggers(pool).await, guards);
    assert_eq!(
        sequence_snapshot(pool).await,
        sequences,
        "owned and standalone sequence state survives late refusal"
    );
    assert_eq!(cas_tokens(pool).await, tokens);
    assert!(next_cas_token(pool).await <= cas_before);
    assert_guards_work(pool).await;
    db.close().await.unwrap();
}

fn assert_archive_omits_recovery_boundary(archive: &DumpContents) {
    assert!(!archive.manifest.cutover_migrations.contains(&475));
    let windows = archive
        .manifest
        .tables
        .iter()
        .find(|table| table.name == "event_instance_windows")
        .unwrap();
    assert!(!windows
        .columns
        .iter()
        .any(|name| name == "attendance_recovered_at"));
    assert_eq!(windows.columns.len(), windows.column_types.len());
    let rows = &archive.buffers["event_instance_windows"];
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|row| !row.contains_key("attendance_recovered_at")));
}

async fn database_clock(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT clock_timestamp()::text")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn assert_recovery_fences(pool: &PgPool, started: &str) {
    let fenced: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_instance_windows WHERE attendance_recovered_at >= $1::timestamptz AND attendance_recovered_at <= clock_timestamp()")
        .bind(started)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        fenced, 2,
        "both windows receive a fence during the operation"
    );
}

fn remove_recovery_boundary(snapshot: &mut Snapshot) {
    let windows = snapshot.get_mut("event_instance_windows").unwrap();
    let index = windows
        .columns
        .iter()
        .position(|(name, _)| name == "attendance_recovered_at")
        .unwrap();
    windows.columns.remove(index);
    for row in &mut windows.rows {
        row.remove(index);
    }
}

#[tokio::test]
async fn pre_0475_current_archive_and_migration_fence_event_instance_windows() {
    let migrations = Migrator::with_migrations(
        CUTOVER_MIGRATIONS
            .iter()
            .filter(|m| m.version != 475)
            .cloned()
            .collect(),
    );
    let Some(db) = database_with_migrations(&migrations).await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let names: Vec<_> = ["event_instance_windows"]
        .into_iter()
        .chain(ATTENDANCE_TABLES)
        .map(str::to_owned)
        .collect();
    let before = snapshot(pool, &names).await;
    let directory = ArchiveDirectory::new();
    let path = directory.path("current-before-0475.ndjson.gz");
    dump(pool, &path).await.unwrap();
    let old = inspect(&path).unwrap();
    assert_eq!(old.manifest.version, DUMP_VERSION);
    assert!(old.manifest.cutover_migrations.contains(&480));
    assert!(old.manifest.missing_tables().is_empty());
    assert_archive_omits_recovery_boundary(&old);
    for name in ATTENDANCE_TABLES {
        assert!(
            !old.buffers[name].is_empty(),
            "current fixture must populate {name}"
        );
    }

    let started = database_clock(pool).await;
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0475_attendance_recovery_boundary.sql"
    ))
    .execute(pool)
    .await
    .unwrap();
    assert_recovery_fences(pool, &started).await;
    let mut after = snapshot(pool, &names).await;
    remove_recovery_boundary(&mut after);
    assert_eq!(after, before, "migration preserves all existing evidence");
    sqlx::query("UPDATE event_instance_windows SET attendance_recovered_at = NULL")
        .execute(pool)
        .await
        .unwrap();
    let nulls: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_instance_windows WHERE attendance_recovered_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        nulls, 2,
        "explicit NULL remains available for new instances"
    );

    forget_moderation_history(pool).await;
    let started = database_clock(pool).await;
    assert!(restore(pool, &path).await.unwrap().ok);
    assert_recovery_fences(pool, &started).await;
    let mut restored = snapshot(pool, &names).await;
    remove_recovery_boundary(&mut restored);
    assert_eq!(
        restored, before,
        "restore preserves instance and attendance evidence"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn v15_archive_restores_and_clears_newer_event_instance_windows_without_backfill() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let preserved = vec![
        "giveaways".to_owned(),
        "giveaway_entries".to_owned(),
        "giveaway_draws".to_owned(),
        "scheduled_events".to_owned(),
        "event_voice_channels".to_owned(),
    ];
    let archived = snapshot(pool, &preserved).await;
    for name in &preserved {
        assert!(
            !archived[name].rows.is_empty(),
            "v15 fixture must populate {name}"
        );
    }
    let directory = ArchiveDirectory::new();
    let mut old = current_archive(pool, &directory).await;
    assert_eq!(old.manifest.version, DUMP_VERSION);
    let newer: Vec<_> = [
        "event_instance_windows",
        "event_attendance_windows",
        "event_voice_sessions",
    ]
    .into_iter()
    .chain(V18_ADDED_TABLES.iter().copied())
    .collect();
    assert_eq!(old.buffers["event_instance_windows"].len(), 2);
    omit_populated_newer_tables(&mut old, &newer);
    old.manifest.version = 15;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-instance-windows-v15.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("released v15 archive remains readable");
    assert_eq!(inspected.manifest.version, 15);
    assert_eq!(inspected.manifest.missing_tables(), newer);
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_eq!(
        snapshot(pool, &preserved).await,
        archived,
        "v15 restores giveaways, mirror and voice claims"
    );
    assert_newer_tables_cleared(pool, &newer, 15).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn v3_prefix_restores_into_migrated_schema_without_retaining_newer_target_data() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let tables = covered_tables(pool).await;
    let before = snapshot(pool, &tables).await;
    let ledgers = vec![
        "_sqlx_migrations".to_owned(),
        "schema_migrations".to_owned(),
    ];
    let ledger_before = snapshot(pool, &ledgers).await;
    let guards = triggers(pool).await;
    let directory = ArchiveDirectory::new();
    let source = directory.path("v4-source.ndjson.gz");
    dump(pool, &source).await.unwrap();
    let mut legacy = inspect(&source).unwrap();
    legacy.manifest.version = 3;
    legacy.manifest.sequence_marks.clear();
    legacy.manifest.tables = DUMP_TABLES
        .iter()
        .take(22)
        .map(|name| {
            let mut table = legacy
                .manifest
                .tables
                .iter()
                .find(|table| table.name == *name)
                .cloned()
                .unwrap_or_else(|| DumpTableInfo {
                    name: (*name).to_owned(),
                    columns: Vec::new(),
                    column_types: Vec::new(),
                    count: 0,
                });
            if let Some(rows) = legacy.buffers.get_mut(*name) {
                for row in rows {
                    for (column, ty) in table.columns.iter().zip(&table.column_types) {
                        let value = row.get_mut(column).unwrap();
                        if let Some(text) = value.as_str() {
                            match ty.as_str() {
                                "bigint" | "integer" | "smallint" => {
                                    *value = json!(text.parse::<i64>().unwrap())
                                }
                                "boolean" => *value = json!(text == "true"),
                                "json" | "jsonb" => *value = serde_json::from_str(text).unwrap(),
                                _ => {}
                            }
                        }
                    }
                }
            }
            table.column_types.clear();
            table
        })
        .collect();
    legacy.manifest.tables.reverse();
    legacy
        .buffers
        .retain(|name, _| DUMP_TABLES.iter().take(22).any(|table| *table == name));
    legacy.rows = legacy.manifest.tables.iter().map(|table| table.count).sum();
    let legacy_path = directory.path("v3-real-migrated-prefix.ndjson.gz");
    write_archive(&legacy_path, &legacy);

    forget_moderation_history(pool).await;
    if let Some(absent_name) = OPTIONAL_LEGACY_TABLES.first() {
        let mut incompatible = copy_contents(&legacy);
        let absent = incompatible
            .manifest
            .tables
            .iter_mut()
            .find(|table| table.name == *absent_name)
            .unwrap();
        absent.columns = vec!["flagged".to_owned()];
        absent.count = 1;
        incompatible.buffers.insert(
            absent_name.to_string(),
            vec![serde_json::Map::from_iter([(
                "flagged".to_owned(),
                json!(true),
            )])],
        );
        incompatible.rows += 1;
        let incompatible_path = directory.path("nonempty-absent-legacy.ndjson.gz");
        write_archive(&incompatible_path, &incompatible);
        let all_tables = actual_tables(pool).await;
        let unchanged = snapshot(pool, &all_tables).await;
        let sequences = sequence_snapshot(pool).await;
        let error = restore(pool, &incompatible_path).await.unwrap_err();
        assert!(error
            .to_string()
            .contains(&format!("{absent_name} is absent from target")));
        assert_eq!(snapshot(pool, &all_tables).await, unchanged);
        assert_eq!(triggers(pool).await, guards);
        assert_eq!(sequence_snapshot(pool).await, sequences);
    }

    let report = restore(pool, &legacy_path).await.unwrap();
    assert!(report.ok, "v3's revision baseline is explicitly counted");
    assert!(report.dropped_columns.is_empty());
    assert_eq!(
        report.initialized_tables,
        BTreeMap::from([("guild_settings_revision".to_owned(), 1)])
    );
    let after = snapshot(pool, &tables).await;
    for (table, archived) in &before {
        if DUMP_TABLES[..22].contains(&table.as_str())
            || V19_ADDED_TABLES.contains(&table.as_str())
            || V20_ADDED_TABLES.contains(&table.as_str())
        {
            assert_eq!(
                &after[table], archived,
                "{table}: native v3 cells survive on real schema"
            );
        } else if table == "guild_settings_revision" {
            assert_eq!(
                after[table].rows,
                vec![vec![Some("true".into()), Some("0".into())]],
                "only required singleton is initialized"
            );
        } else if table == "retention_guild_purge_queue" {
            assert_eq!(
                &after[table], archived,
                "a purge the target had waiting stays queued with its time"
            );
        } else {
            assert!(
                after[table].rows.is_empty(),
                "v3 must clear stale newer data in {table}"
            );
        }
    }
    assert_eq!(triggers(pool).await, guards);
    assert_eq!(snapshot(pool, &ledgers).await, ledger_before);
    let version: i64 = sqlx::query_scalar("INSERT INTO guild_settings (guild_id, key, value, version, updated_by) VALUES ('100000000000000001', 'TWO_BACKUP_TEST', 'true', nextval('guild_settings_version_seq'), 'v3-probe') RETURNING version").fetch_one(pool).await.unwrap();
    assert_eq!(
        version, 2,
        "v3-empty standalone version sequence resumes past the target's issued 1"
    );
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM guild_settings_revision WHERE singleton = TRUE")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        revision, 1,
        "v3 baseline permits the next normal settings write"
    );
    let audit: i64 = sqlx::query_scalar("INSERT INTO guild_settings_audit (guild_id, key, actor) VALUES ('100000000000000001', 'TWO_BACKUP_TEST', 'v3-probe') RETURNING id").fetch_one(pool).await.unwrap();
    assert_eq!(
        audit, 1,
        "v3-missing audit history resumes an empty serial sequence"
    );
    assert_guards_work(pool).await;
    db.close().await.unwrap();
}

/// The bootstrap's service URL with only the database path replaced.
/// TestDatabase::create already refused anything but agent_test with an
/// explicit empty password on agent-testdb:5432 and no query, so the shipped
/// binary below can reach nothing else.
fn fixture_url(db: &TestDatabase) -> String {
    let bootstrap = std::env::var("TWO_TEST_DATABASE_URL").expect("bootstrap already validated");
    let (service, _) = bootstrap
        .rsplit_once('/')
        .expect("validated bootstrap names a database");
    format!("{service}/{}", db.name())
}

/// The drill script interpolates both paths unquoted, as the unit does.
fn shell_word(path: &Path) -> &str {
    let text = path.to_str().expect("UTF-8 path");
    assert!(
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
        "path must not need shell quoting: {text}"
    );
    text
}

/// The shipped drill's own ExecStart body, with only its archive directory and
/// binary replaced, so a changed selector or restore invocation is exercised
/// here rather than a copy of it.
fn shipped_drill_script(archives: &Path, binary: &Path) -> String {
    let unit = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy/two-bot-next-restore-drill.service"),
    )
    .expect("read the shipped restore drill unit");
    // systemd joins a line ending in a backslash with the next one and
    // replaces the backslash with a space (systemd.syntax(7)).
    let joined = unit.replace("\\\n", " ");
    let exec = joined
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .expect("drill unit has an ExecStart");
    let script = exec
        .trim_end()
        .strip_prefix("/usr/bin/bash -o pipefail -c '")
        .and_then(|rest| rest.strip_suffix('\''))
        .expect("drill runs one single-quoted bash -o pipefail script");
    // systemd also unquotes C escapes in the word and turns `%%` into `%`.
    let mut unescaped = String::new();
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek().copied()) {
            ('\\', Some(next @ ('\\' | '"'))) => {
                unescaped.push(next);
                chars.next();
            }
            ('%', Some('%')) => {
                unescaped.push('%');
                chars.next();
            }
            _ => unescaped.push(c),
        }
    }
    let script = unescaped.as_str();
    for shipped in ["/var/backups/two-bot-next/", "/opt/two-bot-next/two-bot "] {
        assert_eq!(script.matches(shipped).count(), 1, "{shipped} in {script}");
    }
    script
        .replace(
            "/var/backups/two-bot-next/",
            &format!("{}/", shell_word(archives)),
        )
        .replace(
            "/opt/two-bot-next/two-bot ",
            &format!("{} ", shell_word(binary)),
        )
}

fn shipped_cli(command: &mut Command, label: &str) -> Output {
    let output = command.output().expect("start the shipped two-bot binary");
    eprintln!(
        "--- {label}: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

async fn schema_version(pool: &PgPool) -> (i64, String, i64) {
    sqlx::query_as(
        "SELECT version, description, (SELECT count(*) FROM _sqlx_migrations) \
         FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Parse the retained-evidence directory from a successful shipped script
/// invocation. The unit now allocates a NEW migrated scratch database per run
/// via `two-bot restore-drill` (retained evidence), instead of restoring into
/// a reused scratch target with `two-bot restore --force`, so there are no
/// per-table count lines on stdout: row fidelity is asserted against the
/// retained `verified.json` receipt and the allocated target below.
fn assert_drill_verified(output: &Output, archive: &Path) -> PathBuf {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "drill failed");
    assert!(
        stdout.contains(&format!(
            "drill: restoring {} into a NEW migrated scratch database",
            archive.display()
        )),
        "the drill must select the newest archive, not the older decoy"
    );
    assert_eq!(stdout.lines().last(), Some("RESTORE VERIFIED"));
    assert!(!stdout.contains("MISMATCH"));
    assert!(
        !stderr.contains("RESTORE FAILED"),
        "drill must not fail a retained scratch rehearsal"
    );
    let dir = stdout
        .lines()
        .find_map(|line| line.strip_prefix("restore-drill: retained evidence "))
        .expect("drill retains its evidence directory on stdout");
    PathBuf::from(dir)
}

/// Direct pool to a drill-allocated target (or the `postgres` allocator).
/// Branch harnesses use an explicit `PgConnectOptions`, never a fenced URL.
async fn drill_target_pool(name: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            PgConnectOptions::new_without_pgpass()
                .host("agent-testdb")
                .port(5432)
                .username("agent_test")
                .password("")
                .database(name)
                .ssl_mode(PgSslMode::Disable),
        )
        .await
        .expect("connect to retained drill target")
}

/// The shipped monthly drill on the complete migrated schema (TOG-11804): the
/// built `two-bot backup`, then the restore drill unit's own ExecStart script
/// twice, as the monthly timer does. Each run allocates a NEW migrated scratch
/// database and retains its evidence; nothing restores into a reused target.
/// CI's backup CLI step supplies the binary; without TWO_BOT_TEST_BACKUP_BIN
/// this skips.
#[tokio::test]
async fn shipped_backup_and_restore_drill_recover_the_complete_migrated_schema() {
    let Some(binary) = std::env::var_os("TWO_BOT_TEST_BACKUP_BIN").map(PathBuf::from) else {
        eprintln!("SKIP shipped restore drill: TWO_BOT_TEST_BACKUP_BIN is not set");
        return;
    };
    let Some(db) = database().await else {
        return;
    };
    let source = db.pool();
    seed(source).await;
    forget_voice_authority_migration(source).await;
    let control_fields_before = voice_control_fields(source).await;
    let tables = covered_tables(source).await;
    let before = snapshot(source, &tables).await;
    let version = schema_version(source).await;
    eprintln!(
        "drill: schema at migration {} {} ({} applied), {} bot-owned tables",
        version.0,
        version.1,
        version.2,
        tables.len()
    );

    let directory = ArchiveDirectory::new();
    let decoy = directory.path("two-funnel-20000101T000000Z.ndjson.gz");
    std::fs::write(&decoy, b"not a backup").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&decoy)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(946_684_800))
        .unwrap();
    let backup = shipped_cli(
        Command::new(&binary)
            .arg("backup")
            .current_dir(&directory.0)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TWO_DATABASE_URL", fixture_url(&db))
            .env("TWO_DATABASE_TLS", "local-only")
            .env("TWO_BACKUP_DIR", &directory.0)
            .env("TWO_BACKUP_KEEP", "14"),
        "two-bot backup",
    );
    assert!(backup.status.success(), "backup failed");
    assert!(String::from_utf8_lossy(&backup.stdout).contains("backup: done"));
    let published: Vec<PathBuf> = std::fs::read_dir(&directory.0)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| *path != decoy)
        .collect();
    let [archive] = published.as_slice() else {
        panic!("exactly one published archive besides the decoy: {published:?}");
    };
    let contents = inspect(archive).unwrap();
    assert_archive_matches(&contents, &before);
    assert_eq!(contents.manifest.events_sequence, 107);
    assert!(
        !contents.manifest.applied_cutover(469),
        "the shipped backup records the simulated pre-0469 source evidence"
    );

    let guard_before = triggers(source).await;
    let script = shipped_drill_script(&directory.0, &binary);
    let evidence_root = directory.path("drill-evidence");
    std::fs::create_dir(&evidence_root).expect("pre-provision retained drill evidence root");
    let mut evidence_dirs = Vec::new();
    for month in 1..=2 {
        let drill = shipped_cli(
            Command::new("/usr/bin/bash")
                .args(["-o", "pipefail", "-c", script.as_str()])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("TWO_DATABASE_TLS", "local-only")
                .env(
                    "TWO_RESTORE_DRILL_BOOTSTRAP_URL",
                    "postgres://agent_test:@agent-testdb:5432/postgres",
                )
                .env("TWO_RESTORE_DRILL_EVIDENCE_DIR", &evidence_root)
                .env("TWO_RESTORE_DRILL_MAX_ARCHIVE_AGE_S", "172800"),
            &format!("restore drill, month {month}"),
        );
        let dir = assert_drill_verified(&drill, archive);
        assert!(
            dir.starts_with(&evidence_root),
            "drill retains evidence under the provisioned root"
        );
        evidence_dirs.push(dir);
    }
    assert_eq!(evidence_dirs.len(), 2);
    assert_ne!(
        evidence_dirs[0], evidence_dirs[1],
        "consecutive drills retain independent evidence"
    );
    let cas_before = next_cas_token(source).await;
    let mut drill_targets = Vec::new();
    for (index, dir) in evidence_dirs.iter().enumerate() {
        let month = index + 1;
        let receipt: Value = serde_json::from_slice(
            &std::fs::read(dir.join("verified.json")).expect("retained verified receipt"),
        )
        .expect("verified receipt is JSON");
        assert_eq!(
            receipt["status"],
            json!("verified"),
            "month {month}: retained receipt"
        );
        let target_name = receipt["target_database"]
            .as_str()
            .expect("verified receipt names its target")
            .to_owned();
        assert!(
            target_name.starts_with("two_next_restore_drill_"),
            "month {month}: drill allocates its own target"
        );
        let retained = std::fs::read(dir.join("archive.ndjson.gz")).expect("retained archive copy");
        assert_eq!(
            retained.len() as u64,
            std::fs::metadata(archive).unwrap().len(),
            "month {month}: retained archive matches the published newest"
        );
        assert_eq!(
            receipt["archive"]["bytes"],
            json!(retained.len() as u64),
            "month {month}: receipt bytes match the retained copy"
        );
        assert_eq!(
            receipt["quarantined_unbans"],
            json!(0),
            "month {month}: terminal fixture expiry stays terminal"
        );
        assert_eq!(
            receipt["dropped_columns"],
            json!({"members": ["backup_identity"]}),
            "month {month}: only the test backup_identity column drops"
        );
        assert_eq!(
            receipt["missing_member_ban_ownership"],
            json!(false),
            "month {month}: ban ownership evidence present"
        );
        assert_eq!(
            receipt["translated_voice_command_roles"],
            json!(0),
            "month {month}: v24 omits retired legacy restrictions"
        );
        assert_eq!(
            receipt["translated_voice_command_role_members"],
            json!(0),
            "month {month}: v24 omits retired legacy restriction members"
        );
        assert_eq!(
            receipt["translated_voice_creation_gates"],
            json!(3),
            "month {month}: legacy creation gates tightened for three guilds"
        );
        assert_eq!(
            receipt["voice_access_controls_added"],
            json!(2),
            "month {month}: translations inserted two guild controls rows"
        );
        assert!(
            receipt["restored"].as_object().is_some(),
            "month {month}: receipt reports per-table restored counts"
        );

        let pool = drill_target_pool(&target_name).await;
        let after = snapshot(&pool, &tables).await;
        for table in &tables {
            eprintln!(
                "drill: month {month} {table:32} source {:5} restored {:5}",
                before[table].rows.len(),
                after[table].rows.len()
            );
        }
        let mut expected = before.clone();
        if let Some(members) = expected.get_mut("members") {
            if let Some(index) = members
                .columns
                .iter()
                .position(|(name, _)| name == "backup_identity")
            {
                members.columns.remove(index);
                for row in &mut members.rows {
                    row.remove(index);
                }
            }
        }
        for legacy in ["voice_command_roles", "voice_command_role_members"] {
            let count: i64 = sqlx::query_scalar(audited(format!(
                "SELECT COUNT(*) FROM {}",
                identifier(legacy)
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                count, 0,
                "month {month}: restore clears retired legacy {legacy}"
            );
        }
        let controls_before = before["voice_access_controls"].rows.len();
        assert_eq!(
            after["voice_access_controls"].rows.len(),
            controls_before + 2,
            "month {month}: the voice replays add the legacy-only guilds"
        );
        let command_roles: Vec<(String, String)> = sqlx::query_as(
            "SELECT guild_id, command_roles::text FROM voice_access_controls \
             ORDER BY guild_id COLLATE \"C\"",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let command_roles: Vec<(String, Value)> = command_roles
            .into_iter()
            .map(|(guild, roles)| (guild, serde_json::from_str(&roles).unwrap()))
            .collect();
        assert_eq!(
            command_roles,
            vec![
                (
                    "100000000000000001".to_owned(),
                    json!({"kick": ["100000000000000041", "100000000000000042"],
                           "template": []}),
                ),
                ("100000000000000002".to_owned(), json!({})),
                ("100000000000000003".to_owned(), json!({})),
                ("100000000000000004".to_owned(), json!({})),
            ],
            "month {month}: v24 omits retired legacy restrictions"
        );
        let control_fields_after = voice_control_fields(&pool).await;
        assert_eq!(
            control_fields_after[0], control_fields_before[0],
            "month {month}: guild ...001's enforced gates were already tighter"
        );
        assert_eq!(
            control_fields_after,
            vec![
                (
                    "100000000000000001".to_owned(),
                    false,
                    Some("100000000000000040".to_owned()),
                ),
                (
                    "100000000000000002".to_owned(),
                    false,
                    Some("100000000000000045".to_owned()),
                ),
                (
                    "100000000000000003".to_owned(),
                    true,
                    Some("100000000000000046".to_owned()),
                ),
                ("100000000000000004".to_owned(), false, None),
            ],
            "month {month}: the 0470 replay merges the legacy creation gates"
        );
        for (table, expected_table) in &expected {
            if [
                "voice_access_controls",
                "voice_command_roles",
                "voice_command_role_members",
                "voice_guild_settings",
            ]
            .contains(&table.as_str())
            {
                continue;
            }
            assert_eq!(
                &after[table], expected_table,
                "month {month}: every archived row in {table}"
            );
        }
        assert_fresh_cas_tokens(&pool, cas_before).await;
        assert_eq!(
            triggers(&pool).await,
            guard_before,
            "month {month}: guards survive"
        );
        let cooldowns: i64 = sqlx::query_scalar("SELECT count(*) FROM xp_cooldowns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            cooldowns, 0,
            "month {month}: excluded throttles are not replayed"
        );
        assert_guards_work(&pool).await;

        let floors = allocation_floors(&pool, &contents.manifest.sequence_marks).await;
        let allocations = allocate_owned_sequences(&pool, false, &floors).await;
        for ((table, column), (next, increment)) in &allocations {
            eprintln!(
                "drill: month {month} sequence {table}.{column} resumed at {next} (increment {increment})"
            );
        }
        assert_default_inserts(&pool, &allocations).await;
        let allocated_version: i64 =
            sqlx::query_scalar("SELECT nextval('guild_settings_version_seq')")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            allocated_version, 84,
            "month {month}: standalone settings version resumes beyond restored max"
        );
        eprintln!(
            "drill: month {month} sequence guild_settings_version_seq resumed at {allocated_version}"
        );
        let inserted_version: i64 = sqlx::query_scalar("INSERT INTO guild_settings (guild_id, key, value, version, updated_by) VALUES ('100000000000000001', 'TWO_BACKUP_TEST', 'true', nextval('guild_settings_version_seq'), 'post-restore') RETURNING version").fetch_one(&pool).await.unwrap();
        assert_eq!(
            inserted_version, 85,
            "month {month}: settings version keeps allocating"
        );
        for (table, statement) in [
            ("internal_nonces", "INSERT INTO internal_nonces SELECT * FROM internal_nonces WHERE nonce_hash = repeat('a', 64)"),
            ("internal_discord_events", "INSERT INTO internal_discord_events SELECT * FROM internal_discord_events WHERE event_hash = repeat('3', 64)"),
            ("internal_idempotency", "INSERT INTO internal_idempotency (caller_hash, key_hash, action, payload_hash, state) VALUES (repeat('b', 64), repeat('c', 64), 'role.assign', repeat('d', 64), 'in_flight')"),
            ("feed_deliveries", "INSERT INTO feed_deliveries SELECT * FROM feed_deliveries WHERE item_key = 'backup:item:pending'"),
            ("self_role_panel_claims", "INSERT INTO self_role_panel_claims SELECT * FROM self_role_panel_claims"),
            ("automod_delivery_claims", "INSERT INTO automod_delivery_claims SELECT * FROM automod_delivery_claims"),
        ] {
            assert_sqlstate(&sqlx::query(audited(statement.to_owned())).execute(&pool).await.unwrap_err(), "23505");
            eprintln!("drill: month {month} replay refused (23505) in {table}");
        }
        pool.close().await;
        drill_targets.push(target_name);
    }
    assert_eq!(drill_targets.len(), 2);
    assert_ne!(
        drill_targets[0], drill_targets[1],
        "consecutive drills allocate independent targets"
    );
    let admin = drill_target_pool("postgres").await;
    for name in &drill_targets {
        sqlx::query(audited(format!("DROP DATABASE \"{name}\"")))
            .execute(&admin)
            .await
            .unwrap();
    }
    admin.close().await;
    db.close().await.unwrap();
}

async fn scheduled_pending(pool: &PgPool) -> (Option<String>, Option<String>, bool) {
    sqlx::query_as(
        "SELECT claim_token, occurrence_nonce, delivery_uncertain
           FROM scheduled_messages WHERE id = $1",
    )
    .bind("pending")
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn restore_refences_pre_0142_pending_scheduled_rows() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO scheduled_messages
           (id, guild_id, channel_id, body, next_run_at, interval_seconds, enabled,
            last_run_at, last_message_id, created_by, created_at, updated_by, updated_at,
            claim_token, claimed_at, occurrence_nonce, delivery_uncertain)
         VALUES ('pending', 'guild', 'channel', 'synthetic body', '2026-10-02T00:00:00Z',
                 60, TRUE, NULL, NULL, 'actor', '2026-10-01T00:00:00Z', 'actor',
                 '2026-10-01T00:00:00Z', 'synthetic-claim', '2026-10-01T00:00:00Z',
                 'synthetic-nonce', FALSE)",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let fresh = directory.path("scheduled.ndjson.gz");
    dump(pool, &fresh).await.unwrap();

    let report = restore(pool, &fresh).await.unwrap();
    assert!(report.ok);
    let (claim, nonce, fenced) = scheduled_pending(pool).await;
    assert_eq!(claim.as_deref(), Some("synthetic-claim"));
    assert_eq!(nonce.as_deref(), Some("synthetic-nonce"));
    assert!(!fenced, "a recorded clear fence restores faithfully");

    let mut old = copy_contents(&inspect(&fresh).unwrap());
    let table = old
        .manifest
        .tables
        .iter_mut()
        .find(|table| table.name == "scheduled_messages")
        .expect("scheduled table in manifest");
    let at = table
        .columns
        .iter()
        .position(|column| column == "delivery_uncertain")
        .expect("fence column in fresh dump");
    table.columns.remove(at);
    if !table.column_types.is_empty() {
        table.column_types.remove(at);
    }
    for row in old
        .buffers
        .get_mut("scheduled_messages")
        .expect("scheduled rows")
    {
        row.remove("delivery_uncertain");
    }
    let archive = directory.path("scheduled-pre0142.ndjson.gz");
    write_archive(&archive, &old);

    let report = restore(pool, &archive).await.unwrap();
    assert!(report.ok);
    let (claim, nonce, fenced) = scheduled_pending(pool).await;
    assert_eq!(claim.as_deref(), Some("synthetic-claim"));
    assert_eq!(nonce.as_deref(), Some("synthetic-nonce"));
    assert!(fenced, "an old archive never proves the occurrence unsent");
    db.close().await.unwrap();
}

#[tokio::test]
async fn pre_0469_archive_replays_when_legacy_voice_tables_are_absent() {
    let Some(source_db) = database().await else {
        return;
    };
    let source = source_db.pool();
    seed(source).await;
    forget_voice_authority_migration(source).await;
    let directory = ArchiveDirectory::new();
    let baseline = directory.path("v24.ndjson.gz");
    dump(source, &baseline).await.unwrap();

    let mut legacy = copy_contents(&inspect(&baseline).unwrap());
    legacy.manifest.version = 23;
    let legacy_row = |cells: &[(&str, &str)]| {
        cells
            .iter()
            .map(|(column, value)| ((*column).to_owned(), json!(value)))
            .collect::<serde_json::Map<String, Value>>()
    };
    let legacy_roles = vec![
        legacy_row(&[("guild_id", "100000000000000001"), ("command", "kick")]),
        legacy_row(&[("guild_id", "100000000000000001"), ("command", "limit")]),
        legacy_row(&[
            ("guild_id", "100000000000000001"),
            ("command", "notavoicecommand"),
        ]),
        legacy_row(&[("guild_id", "100000000000000003"), ("command", "private")]),
    ];
    let legacy_members = vec![
        legacy_row(&[
            ("guild_id", "100000000000000001"),
            ("command", "kick"),
            ("role_id", "100000000000000043"),
        ]),
        legacy_row(&[
            ("guild_id", "100000000000000001"),
            ("command", "notavoicecommand"),
            ("role_id", "100000000000000043"),
        ]),
        legacy_row(&[
            ("guild_id", "100000000000000003"),
            ("command", "private"),
            ("role_id", "100000000000000044"),
        ]),
    ];
    legacy.manifest.tables.push(DumpTableInfo {
        name: "voice_command_roles".to_owned(),
        columns: vec!["guild_id".to_owned(), "command".to_owned()],
        column_types: vec!["text".to_owned(), "text".to_owned()],
        count: legacy_roles.len() as u64,
    });
    legacy.manifest.tables.push(DumpTableInfo {
        name: "voice_command_role_members".to_owned(),
        columns: vec![
            "guild_id".to_owned(),
            "command".to_owned(),
            "role_id".to_owned(),
        ],
        column_types: vec!["text".to_owned(), "text".to_owned(), "text".to_owned()],
        count: legacy_members.len() as u64,
    });
    legacy
        .buffers
        .insert("voice_command_roles".to_owned(), legacy_roles);
    legacy
        .buffers
        .insert("voice_command_role_members".to_owned(), legacy_members);
    legacy.rows += 7;
    let legacy_path = directory.path("v23-pre0469.ndjson.gz");
    write_archive(&legacy_path, &legacy);

    let target_db = database().await.expect("test bootstrap already configured");
    let target = target_db.pool();
    sqlx::raw_sql("DROP TABLE voice_command_role_members; DROP TABLE voice_command_roles;")
        .execute(target)
        .await
        .unwrap();

    let report = restore(target, &legacy_path).await.unwrap();
    assert!(report.ok);
    assert_eq!(report.translated_voice_command_roles, 4);
    assert_eq!(report.translated_voice_command_role_members, 3);
    assert_eq!(report.voice_access_controls_added, 2);
    let command_roles: Vec<(String, String)> = sqlx::query_as(
        "SELECT guild_id, command_roles::text FROM voice_access_controls \
         ORDER BY guild_id COLLATE \"C\"",
    )
    .fetch_all(target)
    .await
    .unwrap();
    let command_roles: Vec<(String, Value)> = command_roles
        .into_iter()
        .map(|(guild, roles)| (guild, serde_json::from_str(&roles).unwrap()))
        .collect();
    assert_eq!(
        command_roles,
        vec![
            (
                "100000000000000001".to_owned(),
                json!({"kick": ["100000000000000041", "100000000000000042"],
                       "limit": [], "template": []}),
            ),
            ("100000000000000002".to_owned(), json!({})),
            (
                "100000000000000003".to_owned(),
                json!({"private": ["100000000000000044"]}),
            ),
            ("100000000000000004".to_owned(), json!({})),
        ],
        "pre-0469 replay merges legacy restrictions even after the legacy tables are dropped"
    );
    source_db.close().await.unwrap();
    target_db.close().await.unwrap();
}
