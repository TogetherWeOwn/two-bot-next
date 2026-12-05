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
use sqlx::{PgPool, Row};
use two_bot_core::backup::dump::{dump, restore, DbDumpError};
use two_bot_core::backup::dump_file::{
    finish_gzip, inspect, is_destination_owned, new_encoder, write_line, DumpContents,
    DumpTableInfo, SequenceMark, DESTINATION_OWNED_COLUMNS, DUMP_TABLES, DUMP_VERSION,
    EXCLUDED_TABLES, OPTIONAL_LEGACY_TABLES, V18_ADDED_TABLES, V19_ADDED_TABLES, V20_ADDED_TABLES,
    V21_ADDED_TABLES,
};
use two_bot_core::realtime_wire::{watermark, Id};
use two_bot_core::voice_access::{
    may_create_room, may_use_command, AccessControls, AccessDecision, AccessDenyReason,
    AccessMember,
};
use two_bot_testsupport::TestDatabase;

// Frozen released v13: the voice pair and token registry, before starboard.
const FROZEN_V13_TABLES: [&str; 101] = [
    "events",
    "members",
    "invite_snapshots",
    "operational_audit_log",
    "moderation_warnings",
    "moderation_scheduled_unbans",
    "moderation_audit",
    "moderation_lockdowns",
    "moderation_idempotency",
    "containment_events",
    "containment_incidents",
    "join_risk_flags",
    "automation_commands",
    "scheduled_messages",
    "sticky_messages",
    "automation_audit_log",
    "tickets",
    "ticket_transcripts",
    "automod_violations",
    "automod_processed_messages",
    "self_role_audit",
    "self_role_panel_claims",
    "self_role_exchanges",
    "self_role_exchange_baselines",
    "automod_delivery_claims",
    "gateway_boot_directives",
    "member_erasure_audit",
    "privacy_opt_outs",
    "guild_analytics_settings",
    "privacy_opt_out_audit",
    "game_activity_guild_aggregates",
    "assistant_monthly_builds",
    "member_levels",
    "member_season_xp",
    "xp_awards",
    "level_role_rewards",
    "level_import_runs",
    "event_rsvps",
    "announcements_audit_log",
    "community_facts",
    "lfg_posts",
    "lfg_roles",
    "lfg_signups",
    "feed_relays",
    "feed_deliveries",
    "web_contract_meta",
    "guild_counters",
    "rank_ladder",
    "rank_snapshots",
    "member_ranks",
    "scheduled_events",
    "scheduled_events_claim",
    "scheduled_events_tombstone",
    "event_voice_channels",
    "event_voice_presence",
    "counter_snapshots",
    "member_exclusions",
    "presence_probe",
    "community_stream_heartbeats",
    "community_scorecard_runs",
    "community_scorecard_alerts",
    "community_scorecard_attempts",
    "gateway_sessions",
    "guild_settings_revision",
    "guild_settings",
    "guild_settings_audit",
    "admin_api_tokens",
    "audit_kill_switch",
    "internal_nonces",
    "internal_clock_high_water",
    "internal_idempotency",
    "internal_action_log",
    "internal_discord_events",
    "internal_event_keys",
    "stream_live_claims",
    "moderation_channel_executions",
    "moderation_member_bans",
    "invite_campaigns",
    "voice_creators",
    "voice_rooms",
    "voice_room_blocks",
    "voice_join_grants",
    "voice_owner_grants",
    "voice_text_companions",
    "voice_access_controls",
    "voice_logging_settings",
    "voice_channel_templates",
    "voice_game_aliases",
    "voice_random_lists",
    "voice_random_list_choices",
    "voice_logging",
    "voice_logging_mention_members",
    "voice_logging_mention_roles",
    "voice_guild_settings",
    "voice_command_roles",
    "voice_command_role_members",
    "voice_vote_kick_audit",
    "voice_create_reservations",
    "retention_guild_purge_queue",
    "retention_deletion_requests",
    "event_store",
];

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
    Some(
        TestDatabase::create(&url, migrations)
            .await
            .expect("create and migrate isolated test database"),
    )
}

struct ArchiveDirectory(PathBuf);

impl ArchiveDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // Same fallback as backup::dump_file's publication tests, not a literal
        // /tmp directory. Controller runs keep every archive in run-owned scratch.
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

// Audit for AssertSqlSafe below: identifiers come from the isolated database's
// catalog and are escaped, or from checked-in allowlists/literal test SQL. The
// fixture is checked-in SQL; no URL, archive cell or external input becomes SQL.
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

async fn pre_attendance_archive(pool: &PgPool, directory: &ArchiveDirectory) -> DumpContents {
    let mut contents = current_archive(pool, directory).await;
    assert_eq!(contents.manifest.version, DUMP_VERSION);
    omit_populated_newer_tables(&mut contents, &ATTENDANCE_TABLES);
    omit_populated_newer_tables(&mut contents, V18_ADDED_TABLES);
    omit_populated_newer_tables(&mut contents, V19_ADDED_TABLES);
    omit_populated_newer_tables(&mut contents, V20_ADDED_TABLES);
    omit_populated_newer_tables(&mut contents, V21_ADDED_TABLES);
    contents
}

fn pre_attendance_missing_tables(contents: &DumpContents) -> Vec<&'static str> {
    let mut missing = contents.manifest.missing_tables();
    assert!(missing.ends_with(V21_ADDED_TABLES));
    missing.truncate(missing.len() - V21_ADDED_TABLES.len());
    assert!(missing.ends_with(V20_ADDED_TABLES));
    missing.truncate(missing.len() - V20_ADDED_TABLES.len());
    assert!(missing.ends_with(V19_ADDED_TABLES));
    missing.truncate(missing.len() - V19_ADDED_TABLES.len());
    assert!(missing.ends_with(V18_ADDED_TABLES));
    missing.truncate(missing.len() - V18_ADDED_TABLES.len());
    assert!(missing.ends_with(&ATTENDANCE_TABLES));
    missing.truncate(missing.len() - ATTENDANCE_TABLES.len());
    missing
}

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
    // Keep actual NULL distinct from the text "NULL" and avoid delimiter-based
    // comparisons (fixtures also contain pipes, newlines, Unicode and JSON text).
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
    // Intentionally not FK order. Children such as lfg_signups precede parents;
    // rows within a table are reversed too. Restore must use its own ordering.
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
        // 0113 retry queue tickets are drawn from the ownership generation.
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
    // Fresh drill targets run real migrations only: the test-only
    // backup_identity allocator does not exist there. Every caller that has
    // it keeps this increment pinned.
    if let Some((_, increment)) = allocated.get(&("members".into(), "backup_identity".into())) {
        assert_eq!(*increment, 3, "test identity uses a non-default increment");
    }
    allocated
}

async fn assert_default_inserts(
    pool: &PgPool,
    allocations: &BTreeMap<(String, String), (i64, i64)>,
) {
    // Every currently migrated owned sequence gets a real DEFAULT allocation
    // through INSERT as well as nextval(). No explicit id is bound here.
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
        // Fresh drill targets run real migrations only: the test-only
        // backup_identity allocator has no target column there, so its case
        // is covered by the reused-target callers instead.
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

#[test]
fn store_inventory_parser_negative_controls_run_without_database() {
    let output = store_inventory_command()
        .arg("--self-test")
        .output()
        .expect("run actual store inventory controls");
    assert!(
        output.status.success(),
        "store inventory controls failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
    // Both chains share the backup. Inventory every persistent store CREATE,
    // plus the explicit quoted, same-file CREATE/DROP authority reference.
    // The helper is not a persistent exclusion. Its runtime success/refusal
    // cleanup is independently covered by admin_registry_repair_acceptance.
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
    // Restore resets every owned serial/identity sequence. Any other sequence
    // must be a deliberate choice: version_seq is restarted explicitly and
    // cas_seq feeds the destination-owned guild_settings.cas_version.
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

    // Independent, freshly migrated destination, not a wipe of the source DB.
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
    // The seed's legacy voice rows are the pre-0469/0470 shape: restore
    // replays both translations instead of round-tripping them into stores
    // nothing reads. Every other table matches the archive exactly; the
    // four voice tables get the translated state asserted below, and that
    // state is the baseline for the restores that follow.
    assert_eq!(report.translated_voice_command_roles, 4);
    assert_eq!(report.translated_voice_command_role_members, 3);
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
                // 'kick' keeps the enforced list over the legacy one,
                // 'limit' moves across empty, 'notavoicecommand' is dropped,
                // 'template' was only ever in the enforced store.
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
        "0469 replay merges legacy restrictions into the enforced store"
    );
    // The 0470 replay then merges the legacy creation switch and command
    // role into the same store, tighten only: guild ...001's enforced
    // values were already tighter than its legacy row and win unchanged,
    // ...002 turns creation off and gains the imported role, ...003 gains
    // the imported role on the row the 0469 replay inserted (which starts
    // from the column defaults, hence creation on), and ...004 has its
    // enforced row inserted with creation off.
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
    // Gate decisions, not row equality: decode every restored row in full —
    // creation switch, required role and per-command restrictions — and run
    // non-admin members through the runtime gates, for all four merge cases.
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
    // ...001: the enforced values were already tighter, so the displaced
    // legacy command role admits nobody and the enforced one still does.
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
        AccessDecision::Deny(AccessDenyReason::CommandRestricted),
        "a legacy restriction with no member roles denies every non-admin"
    );
    // ...002: the imported switch and role land on a permissive row.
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
    // ...003: the imported role lands on the row the 0469 replay inserted,
    // on top of the translated 'private' restriction, so a member needs
    // both roles: either one alone is denied by the other gate.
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
        AccessDecision::Deny(AccessDenyReason::CommandRestricted),
        "the imported role alone does not clear the per-command restriction"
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
    // ...004: the translation inserts the enforced row with creation off;
    // the switch gates creation only, never commands on existing rooms.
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
        // Keep the floors in force before the last restore.
        floors.extend(allocation_floors(pool, &reversed.manifest.sequence_marks).await);
        let cas_before = next_cas_token(pool).await;
        let report = restore(pool, &reversed_path)
            .await
            .expect("restore must ignore manifest and row block order");
        assert!(report.ok);
        assert_eq!(report.translated_voice_command_roles, 4);
        assert_eq!(report.translated_voice_command_role_members, 3);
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
    // dirty_target allocated identities on the target past the restored 313;
    // their rows are gone, but restore must not rewind the allocator onto them.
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
    // Durable dedupe remains enforceable, not merely present in the dump.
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
        "UPDATE web_contract_meta SET guild_id = '100000000000000001';
         INSERT INTO guild_counters (guild_id, human_member_count, human_member_count_at)
         VALUES ('100000000000000001', 42, '2025-01-01T00:00:00Z');",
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

    // A migrated singleton alone is not an installed contract. Restore also
    // accepts a pre-heat target; bring its table back before installing the views.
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
        sqlx::query("UPDATE web_contract_meta SET contract_version = $1, guild_id = 'destination'")
            .bind(installed)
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

    // An older v3 restore could leave the view installed with no backing row.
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
async fn post_0469_archive_restores_voice_stores_verbatim() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    // The post-0469 import -> unrestrict shape: /import mirrored a 'kick'
    // restriction into the legacy tables, then /access unrestrict removed
    // it from the gate's store only. The gate's empty map is authoritative;
    // the legacy row is a stale backout mirror that restore must not
    // resurrect. The ledger still records 0469, unlike the pre-0469 seed.
    sqlx::raw_sql(
        "INSERT INTO voice_access_controls (guild_id, room_creation_enabled, required_role_id, \
             command_roles) \
         VALUES ('100000000000000001', FALSE, '100000000000000040', '{}'::jsonb); \
         INSERT INTO voice_command_roles (guild_id, command) \
         VALUES ('100000000000000001', 'kick'); \
         INSERT INTO voice_command_role_members (guild_id, command, role_id) \
         VALUES ('100000000000000001', 'kick', '100000000000000043');",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let path = directory.path("post-0469.ndjson.gz");
    let manifest = dump(pool, &path).await.unwrap();
    assert!(
        manifest.applied_cutover(469),
        "a migrated source records that 0469 was applied"
    );

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    let report = restore(pool, &path).await.unwrap();
    assert!(report.ok);
    assert_eq!(report.translated_voice_command_roles, 0);
    assert_eq!(report.translated_voice_command_role_members, 0);
    assert_eq!(report.translated_voice_creation_gates, 0);
    assert_eq!(report.voice_access_controls_added, 0);
    // Both stores restore verbatim: the lifted restriction stays lifted and
    // the backout mirror survives untouched.
    let controls: (bool, Option<String>, String) = sqlx::query_as(
        "SELECT room_creation_enabled, required_role_id, command_roles::text \
         FROM voice_access_controls WHERE guild_id = '100000000000000001'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!controls.0, "creation switch round-trips");
    assert_eq!(controls.1.as_deref(), Some("100000000000000040"));
    let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(&controls.2).unwrap();
    assert!(
        parsed.is_empty(),
        "the lifted kick restriction is not resurrected from the mirror: {parsed:?}"
    );
    let gate = AccessControls {
        room_creation_enabled: controls.0,
        required_role: controls.1.as_deref().map(|id| id.parse().unwrap()),
        command_roles: parsed
            .into_iter()
            .map(|(command, ids)| (command, ids.iter().map(|id| id.parse().unwrap()).collect()))
            .collect(),
    };
    assert_eq!(
        may_use_command(
            &gate,
            &AccessMember {
                is_admin: false,
                // Holds the guild-wide required role but not the lifted
                // restriction's old role.
                roles: vec![100_000_000_000_000_040],
            },
            "kick",
        ),
        AccessDecision::Allow,
        "a member without the old role can use the lifted command after restore"
    );
    let mirror: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.command, m.role_id FROM voice_command_roles c \
         JOIN voice_command_role_members m \
           ON m.guild_id = c.guild_id AND m.command = c.command \
         WHERE c.guild_id = '100000000000000001'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        mirror,
        vec![("kick".to_owned(), "100000000000000043".to_owned())],
        "the legacy backout mirror restores verbatim"
    );
    target.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn between_0469_and_0470_archive_replays_only_the_0470_translation() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    // A source that applied 0469 but not 0470: a 'kick' restriction was
    // lifted in the gate's store after 0469 (its legacy mirror row is
    // stale), while /import's creation switch and command role still sit
    // only in voice_guild_settings, never enforced. Restore must replay
    // 0470 and only 0470: the switch and role land in the gate's store,
    // the lifted restriction stays lifted.
    sqlx::raw_sql(
        "INSERT INTO voice_access_controls (guild_id, room_creation_enabled, required_role_id, \
             command_roles) \
         VALUES ('100000000000000001', TRUE, NULL, '{}'::jsonb); \
         INSERT INTO voice_command_roles (guild_id, command) \
         VALUES ('100000000000000001', 'kick'); \
         INSERT INTO voice_command_role_members (guild_id, command, role_id) \
         VALUES ('100000000000000001', 'kick', '100000000000000043'); \
         INSERT INTO voice_guild_settings (guild_id, creation_enabled, unique_names, \
             no_game_label, force_single_game, count_members_without_activity, time_zone, \
             text_channel_name, text_viewer_role_id, command_role_id) \
         VALUES ('100000000000000001', FALSE, TRUE, 'General', FALSE, TRUE, 'Europe/London', \
             'voice-chat', NULL, '100000000000000047'); \
         DELETE FROM _sqlx_migrations WHERE version >= 470;",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let path = directory.path("between-0469-0470.ndjson.gz");
    let manifest = dump(pool, &path).await.unwrap();
    assert!(
        manifest.applied_cutover(469) && !manifest.applied_cutover(470),
        "the simulated source records 0469 applied and 0470 not"
    );

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    let report = restore(pool, &path).await.unwrap();
    assert!(report.ok);
    assert_eq!(report.translated_voice_command_roles, 0);
    assert_eq!(report.translated_voice_command_role_members, 0);
    assert_eq!(report.translated_voice_creation_gates, 1);
    assert_eq!(report.voice_access_controls_added, 0);
    let controls: (bool, Option<String>, String) = sqlx::query_as(
        "SELECT room_creation_enabled, required_role_id, command_roles::text \
         FROM voice_access_controls WHERE guild_id = '100000000000000001'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!controls.0, "the imported creation switch lands off");
    assert_eq!(controls.1.as_deref(), Some("100000000000000047"));
    let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(&controls.2).unwrap();
    assert!(
        parsed.is_empty(),
        "the lifted kick restriction is not resurrected: {parsed:?}"
    );
    let gate = AccessControls {
        room_creation_enabled: controls.0,
        required_role: controls.1.as_deref().map(|id| id.parse().unwrap()),
        command_roles: parsed
            .into_iter()
            .map(|(command, ids)| (command, ids.iter().map(|id| id.parse().unwrap()).collect()))
            .collect(),
    };
    assert!(
        !may_create_room(&gate),
        "creation is off for the guild after restore"
    );
    let roleless = AccessMember {
        is_admin: false,
        roles: Vec::new(),
    };
    assert_eq!(
        may_use_command(&gate, &roleless, "create"),
        AccessDecision::Deny(AccessDenyReason::RequiredRole),
        "the imported command role gates after restore"
    );
    assert_eq!(
        may_use_command(
            &gate,
            &AccessMember {
                is_admin: false,
                // Holds the imported guild-wide role but not the lifted
                // restriction's old role.
                roles: vec![100_000_000_000_000_047],
            },
            "kick",
        ),
        AccessDecision::Allow,
        "the lifted command restriction stays lifted for role holders"
    );
    let mirror: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.command, m.role_id FROM voice_command_roles c \
         JOIN voice_command_role_members m \
           ON m.guild_id = c.guild_id AND m.command = c.command \
         WHERE c.guild_id = '100000000000000001'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        mirror,
        vec![("kick".to_owned(), "100000000000000043".to_owned())],
        "the post-0469 legacy mirror restores verbatim"
    );
    target.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn post_0470_archive_restores_creation_gates_verbatim() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    // The post-0470 import -> lift shape: /import wrote the creation switch
    // and command role to both stores, then /access lifted both in the
    // gate's store only. The permissive gate row is authoritative; the
    // voice_guild_settings columns are a stale backout mirror that restore
    // must not resurrect. The ledger still records 0470.
    sqlx::raw_sql(
        "INSERT INTO voice_access_controls (guild_id, room_creation_enabled, required_role_id, \
             command_roles) \
         VALUES ('100000000000000001', TRUE, NULL, '{}'::jsonb); \
         INSERT INTO voice_guild_settings (guild_id, creation_enabled, unique_names, \
             no_game_label, force_single_game, count_members_without_activity, time_zone, \
             text_channel_name, text_viewer_role_id, command_role_id) \
         VALUES ('100000000000000001', FALSE, TRUE, 'General', FALSE, TRUE, 'Europe/London', \
             'voice-chat', NULL, '100000000000000047');",
    )
    .execute(pool)
    .await
    .unwrap();
    let directory = ArchiveDirectory::new();
    let path = directory.path("post-0470.ndjson.gz");
    let manifest = dump(pool, &path).await.unwrap();
    assert!(
        manifest.applied_cutover(470),
        "a migrated source records that 0470 was applied"
    );

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    let report = restore(pool, &path).await.unwrap();
    assert!(report.ok);
    assert_eq!(report.translated_voice_creation_gates, 0);
    assert_eq!(report.voice_access_controls_added, 0);
    // Both stores restore verbatim: the lifted gates stay lifted and the
    // backout mirror survives untouched (no mirror sync either).
    let controls: Vec<(String, bool, Option<String>)> = voice_control_fields(pool).await;
    assert_eq!(
        controls,
        vec![("100000000000000001".to_owned(), true, None)],
        "the lifted creation switch and role stay lifted"
    );
    let mirror: (bool, Option<String>) = sqlx::query_as(
        "SELECT creation_enabled, command_role_id FROM voice_guild_settings \
         WHERE guild_id = '100000000000000001'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        mirror,
        (false, Some("100000000000000047".to_owned())),
        "the legacy backout mirror restores verbatim"
    );
    let gate = AccessControls {
        room_creation_enabled: controls[0].1,
        required_role: controls[0].2.as_deref().map(|id| id.parse().unwrap()),
        command_roles: BTreeMap::new(),
    };
    assert!(may_create_room(&gate), "creation stays on after restore");
    assert_eq!(
        may_use_command(
            &gate,
            &AccessMember {
                is_admin: false,
                roles: Vec::new(),
            },
            "create",
        ),
        AccessDecision::Allow,
        "a roleless member is not gated by the lifted command role"
    );
    target.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn empty_archived_sequence_tables_keep_the_target_position() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let path = directory.path("seeded.ndjson.gz");
    dump(pool, &path).await.unwrap();
    let mut empty = inspect(&path).unwrap();
    let sequences = owned_sequences(pool).await;
    let sequence_tables: BTreeSet<_> = sequences
        .iter()
        .map(|sequence| sequence.table.as_str())
        .chain(std::iter::once("guild_settings"))
        // Retry tickets share the generation sequence; empty its every source.
        .chain(std::iter::once("moderation_scheduled_unbans"))
        .collect();
    for table in &mut empty.manifest.tables {
        if sequence_tables.contains(table.name.as_str()) {
            table.count = 0;
            empty.buffers.remove(&table.name);
        }
    }
    empty.rows = empty.manifest.tables.iter().map(|table| table.count).sum();
    let empty_path = directory.path("empty-sequences.ndjson.gz");
    write_archive(&empty_path, &empty);
    forget_moderation_history(pool).await;
    let floors = allocation_floors(pool, &empty.manifest.sequence_marks).await;
    let report = restore(pool, &empty_path).await.unwrap();
    assert!(report.ok);
    assert!(report.initialized_tables.is_empty());
    for table in sequence_tables {
        assert_eq!(report.restored[table], 0, "{table} must really be empty");
    }
    let allocations = allocate_owned_sequences(pool, true, &floors).await;
    // The seed binds explicit member rows, so the test identity hands out 17
    // and 20 for the two fixture rows before the dump; the target's own next
    // value is 23, and restore keeps that position rather than rewinding to
    // the configured start. `floors` already pins this exact expectation.
    assert_eq!(
        allocations[&("members".into(), "backup_identity".into())].0,
        floors[&("members".into(), "backup_identity".into())],
    );
    assert_eq!(
        allocations[&("members".into(), "backup_identity".into())].0,
        23
    );
    let version: i64 = sqlx::query_scalar("SELECT nextval('guild_settings_version_seq')")
        .fetch_one(pool)
        .await
        .unwrap();
    // Migration 0331's setval leaves an empty table's sequence at (1, called):
    // 1 counts as issued, and restore never reissues a value.
    assert_eq!(
        version, 2,
        "empty standalone sequence resumes past its own issued start"
    );
    let intent: i64 = sqlx::query_scalar("INSERT INTO internal_idempotency (caller_hash, key_hash, action, payload_hash, state) VALUES (repeat('4', 64), repeat('5', 64), 'event.read', repeat('6', 64), 'in_flight') RETURNING intent_id").fetch_one(pool).await.unwrap();
    assert_eq!(intent, 2);
    let audit: i64 = sqlx::query_scalar("INSERT INTO internal_action_log (intent_id, phase, caller_hash, action) VALUES ($1, 'intent', repeat('4', 64), 'event.read') RETURNING audit_id").bind(intent).fetch_one(pool).await.unwrap();
    assert_eq!(audit, 2);
    let identity: i64 = sqlx::query_scalar("INSERT INTO members (guild_id, member_id) VALUES ('100000000000000001', 'empty-default-member') RETURNING backup_identity").fetch_one(pool).await.unwrap();
    assert_eq!(identity, 26);
    db.close().await.unwrap();
}

const EVENT_INSERT: &str = "INSERT INTO events (event_type, guild_id, occurred_at, source, idempotency_key) VALUES ('member_join', '100000000000000001', now(), 'backup-test', $1) RETURNING id";
const MEMBER_INSERT: &str =
    "INSERT INTO members (guild_id, member_id) VALUES ('100000000000000001', $1) RETURNING backup_identity";
const FACT_INSERT: &str = "INSERT INTO community_facts (guild_id, event_type, source_event_id, occurred_at, source, classifier_version, classification, matched_rule, idempotency_key) VALUES ('100000000000000001', 'rules_accepted', $1, '2026-08-04T00:00:00.000Z', 'backup-test', 'classifier-v1', 'test', 'default', $1) RETURNING id";
const SETTING_INSERT: &str = "INSERT INTO guild_settings (guild_id, key, value, version, updated_by) VALUES ('100000000000000001', 'TWO_BACKUP_TEST', 'true', nextval('guild_settings_version_seq'), $1) RETURNING version";
const BACKUP_IDENTITY: &str = "ALTER TABLE members ADD COLUMN backup_identity BIGINT GENERATED ALWAYS AS IDENTITY (START WITH 17 INCREMENT BY 3) UNIQUE";

async fn insert_returning(pool: &PgPool, statement: &'static str, key: &str) -> i64 {
    sqlx::query_scalar(statement)
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// TOG-12232, the cutover allocator gate: rows alone cannot show values handed
/// out and then deleted, so the archive carries each allocator's mark. Restore
/// resumes past it, keeps a target that is further ahead, and gives restored
/// settings CAS tokens beyond every token the source issued.
#[tokio::test]
async fn restore_never_reissues_values_handed_out_before_their_rows_were_deleted() {
    let Some(db) = database().await else {
        return;
    };
    let source = db.pool();
    seed(source).await;
    // The fixture binds explicit ids; a live source's allocators sit past its rows.
    for sequence in owned_sequences(source).await {
        sqlx::query(audited(format!(
            "SELECT setval($1::regclass, MAX({})::bigint) FROM {}",
            identifier(&sequence.column),
            identifier(&sequence.table)
        )))
        .bind(&sequence.name)
        .execute(source)
        .await
        .unwrap();
    }
    sqlx::query("SELECT setval('guild_settings_version_seq', MAX(version)) FROM guild_settings")
        .execute(source)
        .await
        .unwrap();
    // Insert, then delete, the top rows: the archive holds none of these values.
    let deleted_event = insert_returning(source, EVENT_INSERT, "deleted-top:event").await;
    let deleted_identity = insert_returning(source, MEMBER_INSERT, "deleted-top-member").await;
    let deleted_fact = insert_returning(source, FACT_INSERT, "deleted-top:fact").await;
    let deleted_version = insert_returning(source, SETTING_INSERT, "deleted-top").await;
    sqlx::raw_sql(
        "DELETE FROM events WHERE idempotency_key = 'deleted-top:event'; \
         DELETE FROM members WHERE member_id = 'deleted-top-member'; \
         DELETE FROM community_facts WHERE idempotency_key = 'deleted-top:fact'; \
         DELETE FROM guild_settings WHERE key = 'TWO_BACKUP_TEST';",
    )
    .execute(source)
    .await
    .unwrap();
    // Every other allocator hands out a value too, as a rolled-back insert does.
    for sequence in owned_sequences(source).await {
        sqlx::query("SELECT nextval($1::regclass)")
            .bind(&sequence.name)
            .execute(source)
            .await
            .unwrap();
    }

    let directory = ArchiveDirectory::new();
    let path = directory.path("deleted-top-rows.ndjson.gz");
    let manifest = dump(source, &path).await.unwrap();
    let mut expected = BTreeMap::new();
    for sequence in owned_sequences(source).await {
        let next = sequence_next(source, &sequence.name).await;
        expected.insert((sequence.table, sequence.column), next);
    }
    let version_key = ("guild_settings".to_owned(), "version".to_owned());
    let source_version_next = sequence_next(source, "guild_settings_version_seq").await;
    expected.insert(version_key.clone(), source_version_next);
    let source_cas_next = next_cas_token(source).await;
    expected.insert(
        ("guild_settings".to_owned(), "cas_version".to_owned()),
        source_cas_next,
    );
    assert_eq!(
        manifest
            .sequence_marks
            .iter()
            .map(|mark| (
                (mark.table.clone(), mark.column.clone()),
                mark.next().unwrap()
            ))
            .collect::<BTreeMap<_, _>>(),
        expected,
        "the archive marks every allocator, owned or standalone"
    );
    assert_eq!(
        inspect(&path).unwrap().manifest.sequence_marks,
        manifest.sequence_marks
    );

    let target = database().await.expect("test bootstrap already configured");
    let pool = target.pool();
    sqlx::query(BACKUP_IDENTITY).execute(pool).await.unwrap();
    // A target allocator already further ahead than the archive stays there.
    sqlx::query("SELECT setval(pg_get_serial_sequence('xp_awards', 'id'), 9000)")
        .execute(pool)
        .await
        .unwrap();
    let report = restore(pool, &path).await.unwrap();
    assert!(report.ok);
    assert!(report.dropped_columns.is_empty());
    for sequence in owned_sequences(pool).await {
        let key = (sequence.table, sequence.column);
        // 0113 retry tickets share the ban-ownership allocator without owning
        // a column; restore resumes past them too, not at the ban mark.
        let shared_edge: Option<i64> =
            if key == ("moderation_member_bans".to_owned(), "generation".to_owned()) {
                sqlx::query_scalar(
                    "SELECT MAX(retry_generation)::bigint FROM moderation_scheduled_unbans",
                )
                .fetch_one(pool)
                .await
                .unwrap()
            } else {
                None
            };
        let resumes = if key == ("xp_awards".to_owned(), "id".to_owned()) {
            9001
        } else if let Some(edge) = shared_edge {
            expected[&key].max(edge + sequence.increment)
        } else {
            expected[&key]
        };
        assert_eq!(
            sequence_next(pool, &sequence.name).await,
            resumes,
            "{key:?} resumes at the furthest of mark, rows and target"
        );
    }
    assert_eq!(
        sequence_next(pool, "guild_settings_version_seq").await,
        source_version_next
    );
    let restored_tokens = cas_tokens(pool).await;
    assert!(!restored_tokens.is_empty(), "seeded settings exercise CAS");
    assert!(
        restored_tokens
            .iter()
            .all(|(_, _, token)| *token <= source_cas_next),
        "a stale source CAS token must never match a restored row: {restored_tokens:?}, source next {source_cas_next}"
    );

    let event = insert_returning(pool, EVENT_INSERT, "post-restore:event").await;
    assert!(event > deleted_event, "event {deleted_event} reissued");
    let identity = insert_returning(pool, MEMBER_INSERT, "post-restore-member").await;
    assert!(
        identity > deleted_identity,
        "identity {deleted_identity} reissued"
    );
    // Scorecard runs publish MAX(community_facts.id) as their watermark.
    let fact = insert_returning(pool, FACT_INSERT, "post-restore:fact").await;
    assert!(fact > deleted_fact, "fact {deleted_fact} reissued");
    let version = insert_returning(pool, SETTING_INSERT, "post-restore").await;
    assert!(
        version > deleted_version,
        "version {deleted_version} reissued"
    );

    // An archive written before marks existed cannot meet the gate: it holds
    // only the rows, so the deleted top id comes back (docs/cutover.md).
    let mut unmarked = inspect(&path).unwrap();
    unmarked.manifest.sequence_marks.clear();
    let unmarked_path = directory.path("unmarked.ndjson.gz");
    write_archive(&unmarked_path, &unmarked);
    let fresh = database().await.expect("test bootstrap already configured");
    sqlx::query(BACKUP_IDENTITY)
        .execute(fresh.pool())
        .await
        .unwrap();
    assert!(restore(fresh.pool(), &unmarked_path).await.unwrap().ok);
    assert_eq!(
        insert_returning(fresh.pool(), EVENT_INSERT, "post-restore:event").await,
        deleted_event
    );
    fresh.close().await.unwrap();
    target.close().await.unwrap();
    db.close().await.unwrap();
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
    dump(pool, &source).await.unwrap();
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
    // Dirty sequence state too: rollback must not leave a reset high-water mark.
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

#[tokio::test]
async fn pre_reservation_v4_restores_and_clears_newer_reservation_rows() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM voice_create_reservations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(count > 0, "target contains newer reservation history");
    let directory = ArchiveDirectory::new();
    let source = directory.path("pre-reservation-v4.ndjson.gz");
    let mut encoder = two_bot_core::backup::dump_file::new_encoder();
    use std::io::Write as _;
    encoder
        .write_all(include_bytes!("fixtures/pre-reservation-v4.ndjson"))
        .unwrap();
    std::fs::write(
        &source,
        two_bot_core::backup::dump_file::finish_gzip(encoder).unwrap(),
    )
    .unwrap();
    assert_eq!(inspect(&source).unwrap().manifest.version, 4);
    // Restore fences a destination holding moderation history; this scenario
    // deliberately replaces a reused rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &source).await.unwrap();
    assert!(report.ok);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM voice_create_reservations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "old archives must not retain newer target history"
    );
    for table in [
        "retention_guild_purge_queue",
        "retention_deletion_requests",
        "event_store",
    ] {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "v4 archives predate the v6/v7 tables; restore must clear newer {table} rows"
        );
    }
    let channel: String = sqlx::query_scalar("SELECT channel_id FROM voice_rooms")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(channel, "500", "the archived room is restored");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v8_archive_restores_and_clears_newer_guild_counters() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    let newer = [
        "game_activity_guild_aggregates",
        "assistant_monthly_builds",
        "scheduled_events_claim",
        "scheduled_events_tombstone",
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ];
    omit_populated_newer_tables(&mut old, &newer);
    old.manifest.version = 8;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-guild-counters-v8.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v8 archive remains readable");
    assert_eq!(inspected.manifest.version, 8);
    assert_eq!(pre_attendance_missing_tables(&inspected), newer);
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_newer_tables_cleared(pool, &newer, 8).await;
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v9_archive_restores_and_clears_newer_epoch_claim() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    let newer = [
        "scheduled_events_claim",
        "scheduled_events_tombstone",
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ];
    omit_populated_newer_tables(&mut old, &newer);
    old.manifest.version = 9;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-epoch-claim-v9.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v9 archive remains readable");
    assert_eq!(inspected.manifest.version, 9);
    assert_eq!(pre_attendance_missing_tables(&inspected), newer);
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_newer_tables_cleared(pool, &newer, 9).await;
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v10_archive_restores_and_clears_newer_tombstone() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    // Frozen claim-only v10 shape: the merged v10 writer carried the
    // epoch-claim guard but predates the delete tombstones, token registry
    // event voice pair and starboard tables.
    for name in [
        "scheduled_events_tombstone",
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let rows = old.buffers.remove(name).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {name}");
        old.manifest.tables.retain(|table| table.name != name);
    }
    old.manifest.version = 10;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-tombstone-v10.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v10 archive remains readable");
    assert_eq!(inspected.manifest.version, 10);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "scheduled_events_tombstone",
            "event_voice_channels",
            "event_voice_presence",
            "admin_api_tokens",
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    for name in [
        "scheduled_events_tombstone",
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v10 restore clears newer {name} target rows");
    }
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_events_claim")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        claims > 0,
        "the v10 epoch-claim guard is restored, not discarded"
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v11_archive_restores_and_clears_newer_registry() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    // Frozen tombstone-only v11 shape: the merged v11 writer carried the
    // delete tombstones but predates the token registry event voice pair and starboard tables.
    for name in [
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let rows = old.buffers.remove(name).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {name}");
        old.manifest.tables.retain(|table| table.name != name);
    }
    old.manifest.version = 11;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-registry-v11.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v11 archive remains readable");
    assert_eq!(inspected.manifest.version, 11);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "event_voice_channels",
            "event_voice_presence",
            "admin_api_tokens",
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    for name in [
        "event_voice_channels",
        "event_voice_presence",
        "admin_api_tokens",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v11 restore clears newer {name} target rows");
    }
    let tombstones: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_events_tombstone")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        tombstones > 0,
        "the v11 delete tombstones are restored, not discarded"
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v12_archive_restores_and_clears_newer_event_voice() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    for table in [
        "event_voice_channels",
        "event_voice_presence",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let rows = old.buffers.remove(table).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {table}");
        old.manifest.tables.retain(|info| info.name != table);
    }
    old.manifest.version = 12;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-event-voice-v12.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v12 archive remains readable");
    assert_eq!(inspected.manifest.version, 12);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "event_voice_channels",
            "event_voice_presence",
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    for table in [
        "event_voice_channels",
        "event_voice_presence",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(table)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v12 restore clears newer {table} target rows");
    }
    let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admin_api_tokens")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        tokens > 0,
        "the v12 token registry is restored, not discarded"
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v12_archive_restores_and_clears_newer_starboard_preserving_registry() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    // Frozen registry-present v12 shape: the released writer carried the
    // token registry but predates the event voice pair and starboard tables.
    for name in [
        "event_voice_channels",
        "event_voice_presence",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let rows = old.buffers.remove(name).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {name}");
        old.manifest.tables.retain(|table| table.name != name);
    }
    let registry_tables = vec!["admin_api_tokens".to_owned()];
    let registry_before = snapshot(pool, &registry_tables).await;
    assert!(
        !registry_before["admin_api_tokens"].rows.is_empty(),
        "v12 contains issued tokens"
    );
    old.manifest.version = 12;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-starboard-v12.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v12 archive remains readable");
    assert_eq!(inspected.manifest.version, 12);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "event_voice_channels",
            "event_voice_presence",
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    assert_eq!(
        inspected.manifest.tables.len(),
        99,
        "frozen released v12 coverage"
    );
    assert!(inspected
        .manifest
        .tables
        .iter()
        .any(|table| table.name == "admin_api_tokens" && table.count > 0));
    sqlx::query("UPDATE admin_api_tokens SET label = 'destination-only registry label'")
        .execute(pool)
        .await
        .unwrap();
    assert_ne!(snapshot(pool, &registry_tables).await, registry_before);
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_eq!(
        snapshot(pool, &registry_tables).await,
        registry_before,
        "v12 restores the archived registry instead of clearing or retaining destination tokens"
    );
    for name in [
        "event_voice_channels",
        "event_voice_presence",
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v12 restore clears newer {name} target rows");
    }
    let tombstones: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_events_tombstone")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        tombstones > 0,
        "the v12 delete tombstones are restored, not discarded"
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v13_archive_restores_voice_and_registry_and_clears_newer_starboard() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let restored_tables = vec![
        "event_voice_channels".to_owned(),
        "event_voice_presence".to_owned(),
        "admin_api_tokens".to_owned(),
    ];
    let archived = snapshot(pool, &restored_tables).await;
    for name in &restored_tables {
        assert!(
            !archived[name].rows.is_empty(),
            "v13 fixture must contain {name}"
        );
    }
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    for name in [
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        assert!(
            !old.buffers.remove(name).unwrap().is_empty(),
            "destination must start with starboard {name} rows"
        );
    }
    // Literal released inventory, not today's prefix or a version-waiver array.
    old.manifest
        .tables
        .retain(|table| FROZEN_V13_TABLES.contains(&table.name.as_str()));
    assert_eq!(
        old.manifest
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .collect::<Vec<_>>(),
        FROZEN_V13_TABLES
    );
    old.manifest.version = 13;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("frozen-pre-starboard-v13.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("released v13 voice-and-registry archive inspects");
    assert_eq!(inspected.manifest.version, 13);
    assert_eq!(inspected.manifest.tables.len(), 101);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    for name in &restored_tables {
        assert!(
            inspected
                .manifest
                .tables
                .iter()
                .any(|table| table.name == *name && table.count > 0),
            "v13 archived nonempty {name}"
        );
    }
    // Remove both voice tables and change the registry in the destination. A
    // no-op restore or blanket clearing of later tables cannot satisfy equality.
    sqlx::query("DELETE FROM event_voice_presence")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM event_voice_channels")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE admin_api_tokens SET label = 'destination-only registry label'")
        .execute(pool)
        .await
        .unwrap();
    let dirty = snapshot(pool, &restored_tables).await;
    for name in &restored_tables {
        assert_ne!(
            dirty[name], archived[name],
            "destination must differ for {name}"
        );
    }
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_eq!(
        snapshot(pool, &restored_tables).await,
        archived,
        "v13 restores archived voice rows and issued tokens, not destination data"
    );
    for name in [
        "starboard_config",
        "starboard_starrers",
        "starboard_posts",
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v13 restore clears newer {name} destination rows");
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn v14_archive_restores_and_clears_newer_giveaways() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let preserved = vec![
        "starboard_config".to_owned(),
        "starboard_starrers".to_owned(),
        "starboard_posts".to_owned(),
        "event_voice_channels".to_owned(),
        "event_voice_presence".to_owned(),
        "admin_api_tokens".to_owned(),
    ];
    let archived = snapshot(pool, &preserved).await;
    for name in &preserved {
        assert!(
            !archived[name].rows.is_empty(),
            "v14 fixture must populate {name}"
        );
    }
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    for name in [
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let rows = old.buffers.remove(name).unwrap();
        assert!(!rows.is_empty(), "fixture must populate newer {name}");
        old.manifest.tables.retain(|table| table.name != name);
    }
    assert_eq!(old.manifest.tables.len(), 104, "released v14 inventory");
    assert_eq!(&DUMP_TABLES[..101], FROZEN_V13_TABLES.as_slice());
    assert_eq!(
        &DUMP_TABLES[101..104],
        ["starboard_config", "starboard_starrers", "starboard_posts"]
    );
    old.manifest.version = 14;
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let old_path = directory.path("pre-giveaways-v14.ndjson.gz");
    write_archive(&old_path, &old);
    let inspected = inspect(&old_path).expect("pre-change v14 archive remains readable");
    assert_eq!(inspected.manifest.version, 14);
    assert_eq!(
        pre_attendance_missing_tables(&inspected),
        [
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows"
        ]
    );
    sqlx::query("DELETE FROM starboard_starrers")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM starboard_posts")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM starboard_config")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM event_voice_presence")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM event_voice_channels")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE admin_api_tokens SET label = 'destination-only registry label'")
        .execute(pool)
        .await
        .unwrap();
    let dirty = snapshot(pool, &preserved).await;
    for name in &preserved {
        assert_ne!(
            dirty[name], archived[name],
            "dirty destination must differ for {name}"
        );
    }
    // This test deliberately replaces a reused isolated rehearsal target.
    forget_moderation_history(pool).await;
    let report = restore(pool, &old_path).await.unwrap();
    assert!(report.ok);
    assert_eq!(
        snapshot(pool, &preserved).await,
        archived,
        "v14 restores starboard, voice and registry data"
    );
    for name in [
        "giveaways",
        "giveaway_entries",
        "giveaway_draws",
        "event_instance_windows",
    ] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "v14 restore clears newer {name} target rows");
    }
    for name in ["event_voice_channels", "event_voice_presence"] {
        let count: i64 = sqlx::query_scalar(audited(format!(
            "SELECT COUNT(*) FROM {}",
            identifier(name)
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(count > 0, "the v14 {name} rows are restored, not discarded");
    }
    let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admin_api_tokens")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        tokens > 0,
        "the v12 token registry is restored, not discarded"
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(members > 0, "older covered data is restored, not discarded");
    db.close().await.unwrap();
}

#[tokio::test]
async fn v16_archive_restores_instance_windows_and_clears_attendance() {
    let Some(db) = database().await else {
        return;
    };
    let pool = db.pool();
    let attendance: Vec<_> = ATTENDANCE_TABLES
        .into_iter()
        .chain(V18_ADDED_TABLES.iter().copied())
        .collect();
    assert_newer_tables_cleared(pool, &attendance, 16).await;
    seed(pool).await;
    let last_session: i64 = sqlx::query_scalar("SELECT MAX(id) FROM event_voice_sessions")
        .fetch_one(pool)
        .await
        .unwrap();
    let names = vec!["event_instance_windows".to_owned()];
    let mut archived = snapshot(pool, &names).await;
    assert_eq!(archived[&names[0]].rows.len(), 2);
    remove_recovery_boundary(&mut archived);

    // Freeze the released table names independently of the current inventory.
    // Shape the seeded rows and metadata to match the pre-0475 release.
    let released: BTreeSet<&str> = FROZEN_V13_TABLES
        .iter()
        .copied()
        .chain([
            "starboard_config",
            "starboard_starrers",
            "starboard_posts",
            "giveaways",
            "giveaway_entries",
            "giveaway_draws",
            "event_instance_windows",
        ])
        .collect();
    assert_eq!(released.len(), 108);
    let directory = ArchiveDirectory::new();
    let mut old = pre_attendance_archive(pool, &directory).await;
    old.manifest
        .tables
        .retain(|table| released.contains(table.name.as_str()));
    old.buffers
        .retain(|name, _| released.contains(name.as_str()));
    assert_eq!(old.manifest.tables.len(), released.len());
    let windows = old
        .manifest
        .tables
        .iter_mut()
        .find(|table| table.name == names[0])
        .unwrap();
    let boundary = windows
        .columns
        .iter()
        .position(|name| name == "attendance_recovered_at")
        .unwrap();
    windows.columns.remove(boundary);
    windows.column_types.remove(boundary);
    for row in old.buffers.get_mut(&names[0]).unwrap() {
        assert!(row.remove("attendance_recovered_at").is_some());
    }
    old.manifest.version = 16;
    old.manifest
        .cutover_migrations
        .retain(|version| *version < 480 && *version != 475);
    old.rows = old.manifest.tables.iter().map(|table| table.count).sum();
    let path = directory.path("released-v16-populated.ndjson.gz");
    write_archive(&path, &old);
    let inspected = inspect(&path).unwrap();
    assert_eq!(inspected.manifest.version, 16);
    let omissions = [
        attendance.as_slice(),
        V19_ADDED_TABLES,
        V20_ADDED_TABLES,
        V21_ADDED_TABLES,
    ]
    .concat();
    assert_eq!(inspected.manifest.missing_tables(), omissions);
    assert_archive_omits_recovery_boundary(&inspected);

    sqlx::query("DELETE FROM event_instance_windows")
        .execute(pool)
        .await
        .unwrap();
    assert!(snapshot(pool, &names).await[&names[0]].rows.is_empty());
    forget_moderation_history(pool).await;
    let started = database_clock(pool).await;
    assert!(restore(pool, &path).await.unwrap().ok);
    assert_recovery_fences(pool, &started).await;
    let mut restored = snapshot(pool, &names).await;
    remove_recovery_boundary(&mut restored);
    assert_eq!(restored, archived);
    assert_newer_tables_cleared(pool, &attendance, 16).await;
    let safe_defaults: bool = sqlx::query_scalar(
        "INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at)
         VALUES ('1001', '1002', '1003', now())
         RETURNING id > $1 AND cardinality(event_keys) = 0 AND channel_name = ''
             AND name_observed_at IS NULL AND left_at IS NULL AND NOT is_bot AND NOT afk",
    )
    .bind(last_session)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        safe_defaults,
        "restore preserves defaults and the allocator floor"
    );
    db.close().await.unwrap();
}

fn assert_archive_omits_recovery_boundary(archive: &DumpContents) {
    // Later migrations may be recorded while 0475 is still missing.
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
    // Build the pre-0475 schema and ledger so the current writer reads both
    // from PostgreSQL.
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
    // The v15 archive carries no windows. A destination window must not
    // survive, and no window may be invented from the restored bindings.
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
    // The frozen writer's fixture is tested in backup_roundtrip. Here synthesize
    // its required 22-table envelope using valid REAL migrated prefix rows, and
    // omit every later table to exercise cutover compatibility (no fake DDL).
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

    // Missing legacy subsystems may be omitted only when their archive is empty.
    // Refuse nonempty data BEFORE touching current tables or guard modes.
    // No optional-legacy table exists in this tree (every covered table is
    // migrated), so there is no live absent table to poison: the refusal
    // below runs only while the coverage list names one. Forgetting moderation
    // history stays unconditional: the v3 restore below requires it.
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
    // Drill evidence for the CI log. The CLI never prints database URLs.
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

    // An older archive the newest-file selector must pass over.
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

    // Each run allocates a NEW migrated scratch database and retains its
    // evidence, as the drill unit does. Nothing restores into a reused target.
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
                // The unit's own `Environment=` bound; the archive is seconds old.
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
        // The retained copy must be the newest published archive, not the decoy.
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
        // The test-only backup_identity column rides the archive but has no
        // migrated target column; restore reports it dropped, never lost rows.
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
            json!(4),
            "month {month}: legacy restrictions translated"
        );
        assert_eq!(
            receipt["translated_voice_command_role_members"],
            json!(3),
            "month {month}: legacy restriction members translated"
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
        // The test-only backup_identity column rides the archive but has no
        // migrated target column; restore drops it (see receipt above) while
        // every real column round-trips exactly.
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
        assert_eq!(
            after["voice_command_roles"].rows.len(),
            0,
            "month {month}: the 0469 replay empties the legacy tables"
        );
        assert_eq!(after["voice_command_role_members"].rows.len(), 0);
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
                           "limit": [], "template": []}),
                ),
                ("100000000000000002".to_owned(), json!({})),
                (
                    "100000000000000003".to_owned(),
                    json!({"private": ["100000000000000044"]}),
                ),
                ("100000000000000004".to_owned(), json!({})),
            ],
            "month {month}: the 0469 replay merges legacy restrictions"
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
    // Only the two generated drill-owned targets verified above are removed.
    // The shipped allocator never drops databases or prunes drill evidence.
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
    // A live pending occurrence as a pre-0142 writer left it: claimed with a
    // nonce while the fence column did not exist yet.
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

    // A current archive restores the recorded fence faithfully.
    let report = restore(pool, &fresh).await.unwrap();
    assert!(report.ok);
    let (claim, nonce, fenced) = scheduled_pending(pool).await;
    assert_eq!(claim.as_deref(), Some("synthetic-claim"));
    assert_eq!(nonce.as_deref(), Some("synthetic-nonce"));
    assert!(!fenced, "a recorded clear fence restores faithfully");

    // Strip the fence column the way a pre-0142 writer never wrote it: the
    // manifest entry (with its parallel type) and every row cell go together.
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
