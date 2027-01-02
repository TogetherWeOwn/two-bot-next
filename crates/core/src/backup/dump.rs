//! Live dump/restore against Postgres (needs the crate `db` feature).
//!
//! Port of the database half of legacy `src/store/dump.ts`.
//!
//! ## Value encoding
//!
//! Legacy stored native JSON values per cell. This port stores Postgres
//! text-output form (`SELECT "col"::text`, one `Option<String>` per cell)
//! with the column type recorded per table in the manifest, and restores
//! with a `$n::type` cast per column. Postgres text output → input is the
//! canonical round trip for every type the bot owns (text, integers,
//! timestamptz, booleans, json/jsonb, bytea hex, arrays, enums, intervals),
//! so fidelity holds without per-type Rust decoding, and the dump reader
//! never interpolates untrusted bytes into SQL — only table/column names,
//! which are gated by [`is_dump_table`] and re-checked at interpolation.
//!
//! ## Snapshot isolation
//!
//! The dump runs in a single `REPEATABLE READ` transaction: every table is
//! read as of the same instant, so the bot does not have to be stopped to
//! take a backup.

use std::collections::BTreeMap;
use std::path::Path;

use futures_util::TryStreamExt;
use serde_json::{Map, Value};
use sqlx::{PgPool, Row};
use thiserror::Error;

use super::dump_file::{
    cell_input, inspect, is_destination_owned, is_dump_table, DumpContents, DumpError,
    DumpManifest, DumpTableInfo, DumpWriter, SequenceMark, DUMP_TABLES, DUMP_VERSION,
    OPTIONAL_LEGACY_TABLES, ROWLESS_ALLOCATORS,
};
use super::guild_config::unix_now_iso;

/// Database-side dump/restore failure.
#[derive(Debug, Error)]
pub enum DbDumpError {
    #[error("dump file: {0}")]
    File(#[from] DumpError),
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Refused(String),
}

/// Tables omitted from archives but cleared along with restored data.
const CLEARED_EXCLUDED_TABLES: &[&str] = &[
    "voice_heat_hours",
    "backfill_metadata_daily_counts",
    "steam_member_games",
    "steam_member_links",
    "music_favorites",
    "music_member_settings",
    "music_play_history",
    "music_playlist_items",
    "music_playlists",
    "voice_command_roles",
    "voice_command_role_members",
];

/// What an erasure leaves behind, and the time in it: the newer one always wins.
pub const ERASURE_FENCES: &[(&str, &str)] = &[
    ("steam_member_erasure_fences", "erased_at"),
    ("music_member_erasure_fences", "fenced_at"),
];

/// SQL: a fingerprint of the `events` row that a waiting message names. The
/// gateway notes such a message in `backfill_cursors`, as the family
/// `late-message:<guild>:<events row id>:<message time>`. NULL if that row is
/// gone, and for every other cursor.
///
/// In another database, or after a restore, the same id can be another member's
/// row. So a note may only stay with, or go to, a row with the same fingerprint.
/// It is a hash because the key of the row has the member ID in it.
pub const WAITING_FOR_ROW: &str = "(SELECT encode(sha256(convert_to(
        events.idempotency_key || ' ' || extract(epoch FROM events.recorded_at::timestamptz), 'UTF8')), 'hex')
    FROM events WHERE events.id =
        CASE WHEN starts_with(family, 'late-message:') THEN split_part(family, ':', 3)::bigint END)";

/// Total, locale-independent order even for composite keys or tables without
/// a primary key. Text output is the archive's representation; equal sort keys
/// therefore mean identical archived rows (including JSON and binary columns).
fn order_for(columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| format!("\"{}\"::text COLLATE \"C\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Postgres caps a statement at 65535 bound parameters. Stay well under.
///
/// This bounds multi-row INSERT pages on the *restore* path only. It must
/// never size the *dump* SELECT: a bind-parameter ceiling is not a memory
/// budget, and buffering a whole page before the bounded writer sees any row
/// lets multi-megabyte source cells exhaust memory before the decoded-line
/// refusal (TOG-9970 finding 5). The dump streams row-by-row instead.
fn batch_size_for(column_count: usize) -> usize {
    (60_000 / column_count.max(1) as i64).max(1) as usize
}

/// Mark a dynamically built statement as manually audited (sqlx 0.9 gate).
///
/// Audit, in one place so every interpolation site shares it: each
/// interpolated identifier is either an [`is_dump_table`] allowlist member
/// (re-checked for file-supplied names), a fixed restore-only name from
/// `CLEARED_EXCLUDED_TABLES` or `ROWLESS_ALLOCATORS`, or came from the target database itself
/// (`information_schema` / `pg_attribute`) and is double-quote-escaped;
/// limits/offsets are integers; row values travel only as bound parameters.
/// File-supplied *values* never reach this function.
fn audited(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

/// Live columns + `format_type()` spellings, in ordinal order.
async fn columns_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
) -> Result<Vec<(String, String)>, DbDumpError> {
    let rows = sqlx::query(
        "SELECT column_name, format_type(atttypid, atttypmod) AS type_name \
         FROM information_schema.columns \
         JOIN pg_attribute ON attrelid = (quote_ident(table_schema) || '.' || quote_ident(table_name))::regclass \
           AND attname = column_name \
         WHERE table_schema = current_schema() AND table_name = $1 \
         ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("column_name"),
                r.get::<String, _>("type_name"),
            )
        })
        .collect())
}

async fn count_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
) -> Result<i64, DbDumpError> {
    let row: (i64,) = sqlx::query_as(audited(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.0)
}

/// Allocators not OWNED BY a column, keyed by the column they feed.
const STANDALONE_SEQUENCES: &[(&str, &str, &str)] = &[
    ("guild_settings", "version", "guild_settings_version_seq"),
    ("guild_settings", "cas_version", "guild_settings_cas_seq"),
];

/// `(column, sequence)` for every serial AND identity sequence owned by a
/// column of `table`, including columns not named `id`, from the catalog
/// rather than a hardcoded list or archive-supplied names. Standalone
/// allocators that exist follow.
/// https://www.postgresql.org/docs/16/functions-info.html
async fn table_sequences(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
) -> Result<Vec<(String, String)>, DbDumpError> {
    let mut sequences: Vec<(String, String)> = sqlx::query_as(
        // Not information_schema: it hides a table whose rows the login may not read,
        // and the backup login has only the sequences of ROWLESS_ALLOCATORS.
        "SELECT attname::text, \
         pg_get_serial_sequence(quote_ident(nspname) || '.' || quote_ident(relname), attname) \
         FROM pg_attribute JOIN pg_class c ON c.oid = attrelid \
         JOIN pg_namespace n ON n.oid = relnamespace \
         WHERE nspname = current_schema() AND relname = $1 AND relkind IN ('r', 'p') \
         AND attnum > 0 AND NOT attisdropped AND pg_get_serial_sequence(\
         quote_ident(nspname) || '.' || quote_ident(relname), attname) IS NOT NULL \
         ORDER BY attnum",
    )
    .bind(table)
    .fetch_all(&mut **tx)
    .await?;
    for (owner, column, sequence) in STANDALONE_SEQUENCES {
        if *owner != table {
            continue;
        }
        let (exists,): (bool,) = sqlx::query_as("SELECT to_regclass($1) IS NOT NULL")
            .bind(*sequence)
            .fetch_one(&mut **tx)
            .await?;
        if exists {
            sequences.push(((*column).to_owned(), (*sequence).to_owned()));
        }
    }
    Ok(sequences)
}

/// A sequence's definition and live position. Sequences are not MVCC: inside
/// the dump's snapshot this reads the current position, which is at or beyond
/// every value the snapshot can contain.
struct SequenceState {
    quoted: String,
    start: i64,
    increment: i64,
    min: i64,
    max: i64,
    last_value: i64,
    is_called: bool,
}

async fn sequence_state(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sequence: &str,
) -> Result<SequenceState, DbDumpError> {
    let (quoted, start, increment, min, max): (String, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT quote_ident(n.nspname) || '.' || quote_ident(c.relname), \
         s.seqstart, s.seqincrement, s.seqmin, s.seqmax \
         FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE s.seqrelid = $1::regclass",
    )
    .bind(sequence)
    .fetch_one(&mut **tx)
    .await?;
    let (last_value, is_called): (i64, bool) = sqlx::query_as(audited(format!(
        "SELECT last_value, is_called FROM {quoted}"
    )))
    .fetch_one(&mut **tx)
    .await?;
    Ok(SequenceState {
        quoted,
        start,
        increment,
        min,
        max,
        last_value,
        is_called,
    })
}

/// Restart transactionally rather than using setval (which survives rollback),
/// at the furthest of: the configured start, one step past the restored rows,
/// the archive's mark and the target's own position. A restore therefore never
/// reissues a value the source or the target already handed out, including
/// one whose row was deleted (the cutover allocator gate).
/// Catalog identifiers are quoted by Postgres; restart values are checked i64s.
/// `sources` are every restored (table, column) allocated from `sequence`; the
/// first names it in refusals and supplies the archive mark. It resumes past
/// the edge across all of them.
/// <https://www.postgresql.org/docs/16/sql-altersequence.html>
async fn restart_sequence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sources: &[(&str, &str)],
    sequence: &str,
    mark: Option<&SequenceMark>,
) -> Result<(), DbDumpError> {
    let state = sequence_state(tx, sequence).await?;
    let (table, column) = sources[0];
    let exhausted =
        || DbDumpError::Refused(format!("{table}.{column}: restored sequence exhausted"));
    let ascending = state.increment > 0;
    let aggregate = if ascending { "MAX" } else { "MIN" };
    let mut edge: Option<i64> = None;
    for (source_table, source_column) in sources {
        let quoted_column = format!("\"{}\"", source_column.replace('"', "\"\""));
        let (value,): (Option<i64>,) = sqlx::query_as(audited(format!(
            "SELECT {aggregate}({quoted_column})::bigint FROM {source_table}"
        )))
        .fetch_one(&mut **tx)
        .await?;
        edge = match (edge, value) {
            (Some(a), Some(b)) if ascending => Some(a.max(b)),
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    let own = if state.is_called {
        state.last_value.checked_add(state.increment)
    } else {
        Some(state.last_value)
    };
    let mut candidates = vec![state.start, own.ok_or_else(exhausted)?];
    if let Some(edge) = edge {
        candidates.push(edge.checked_add(state.increment).ok_or_else(exhausted)?);
    }
    if let Some(mark) = mark {
        if mark.increment.signum() != state.increment.signum() {
            return Err(DbDumpError::Refused(format!(
                "{table}.{column}: archived sequence mark runs the other way from the target"
            )));
        }
        candidates.push(mark.next().ok_or_else(exhausted)?);
    }
    let next = if ascending {
        candidates.into_iter().max()
    } else {
        candidates.into_iter().min()
    }
    .ok_or_else(exhausted)?;
    if !(state.min..=state.max).contains(&next) {
        return Err(exhausted());
    }
    sqlx::query(audited(format!(
        "ALTER SEQUENCE {} RESTART WITH {next}",
        state.quoted
    )))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Write every bot-owned table to `out_path` as one consistent snapshot.
pub async fn dump(pool: &PgPool, out_path: &Path) -> Result<DumpManifest, DbDumpError> {
    let mut tx = pool.begin().await?;
    // Must be the first statement in the transaction, before any query.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;

    let mut tables: Vec<DumpTableInfo> = Vec::with_capacity(DUMP_TABLES.len());
    for name in DUMP_TABLES {
        if !is_dump_table(name) {
            return Err(DbDumpError::Refused(format!("{name} is not a dump table")));
        }
        let cols = columns_of(&mut tx, name).await?;
        if cols.is_empty() {
            if OPTIONAL_LEGACY_TABLES.contains(name) {
                continue;
            }
            return Err(DbDumpError::Refused(format!(
                "table {name} does not exist in the target — run migrations first (S6 owns the schema)"
            )));
        }
        let count = count_of(&mut tx, name).await? as u64;
        let cols: Vec<_> = cols
            .into_iter()
            .filter(|(c, _)| !is_destination_owned(name, c))
            .collect();
        tables.push(DumpTableInfo {
            name: (*name).to_owned(),
            columns: cols.iter().map(|(c, _)| c.clone()).collect(),
            column_types: cols.iter().map(|(_, t)| t.clone()).collect(),
            count,
        });
    }

    let seq: (i64,) = sqlx::query_as("SELECT COALESCE(MAX(id), 0) FROM events")
        .fetch_one(&mut *tx)
        .await?;
    // An absent ledger is valid on a fresh source. Check before selecting:
    // catching 42P01 inside this transaction would leave every later query
    // aborted (25P02). Errors from an existing ledger still propagate.
    let (has_ledger,): (bool,) =
        sqlx::query_as("SELECT to_regclass('schema_migrations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    let migrations: Vec<(String,)> = if has_ledger {
        sqlx::query_as("SELECT id::text FROM schema_migrations ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| DbDumpError::Refused(format!("cannot read schema_migrations: {e}")))?
    } else {
        Vec::new()
    };
    // The cutover ledger is the one restore gates behavior on (see the 0469
    // replay): only a source that had not applied 0469 holds authoritative
    // voice restrictions in the legacy tables. Same absent-ledger care as
    // above; only successful applications count as applied.
    let (has_cutover_ledger,): (bool,) =
        sqlx::query_as("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    let cutover_migrations: Vec<(i64,)> = if has_cutover_ledger {
        sqlx::query_as("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| DbDumpError::Refused(format!("cannot read _sqlx_migrations: {e}")))?
    } else {
        Vec::new()
    };

    let mut sequence_marks = Vec::new();
    let marked = tables.iter().map(|table| table.name.as_str());
    for table in marked.chain(ROWLESS_ALLOCATORS.iter().map(|(table, _)| *table)) {
        for (column, sequence) in table_sequences(&mut tx, table).await? {
            if !is_dump_table(table) && !ROWLESS_ALLOCATORS.contains(&(table, &column)) {
                continue;
            }
            let state = sequence_state(&mut tx, &sequence).await?;
            sequence_marks.push(SequenceMark {
                table: table.to_owned(),
                column,
                last_value: state.last_value,
                is_called: state.is_called,
                increment: state.increment,
            });
        }
    }

    let has_journal: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.rollback_journal', current_schema())) IS NOT NULL",
    )
    .fetch_one(&mut *tx)
    .await?;
    let manifest = DumpManifest {
        kind: "manifest".to_owned(),
        version: if has_journal { DUMP_VERSION } else { 24 },
        created_at: unix_now_iso(),
        tables,
        events_sequence: seq.0,
        schema_migrations: migrations.into_iter().map(|(id,)| id).collect(),
        cutover_migrations: cutover_migrations
            .into_iter()
            .map(|(version,)| version)
            .collect(),
        sequence_marks,
    };

    let mut writer = DumpWriter::new(out_path)?;
    #[expect(
        clippy::expect_used,
        reason = "DumpManifest contains only infallible string, integer, and list JSON fields"
    )]
    let manifest_value = serde_json::to_value(&manifest).expect("manifest serialises");
    writer.write_line(&manifest_value)?;

    let mut rows: u64 = 0;
    for table in &manifest.tables {
        let quoted: Vec<String> = table
            .columns
            .iter()
            .map(|c| format!("\"{}\"::text", c.replace('"', "\"\"")))
            .collect();
        let select_list = quoted.join(", ");
        let order = order_for(&table.columns);
        let mut stream = sqlx::query(audited(format!(
            "SELECT {select_list} FROM {} ORDER BY {order}",
            table.name
        )))
        .fetch(&mut *tx);
        while let Some(row) = stream.try_next().await? {
            let mut data = Map::with_capacity(table.columns.len());
            for (i, col) in table.columns.iter().enumerate() {
                let raw: Option<String> = row.try_get(i).map_err(|e| {
                    DbDumpError::Refused(format!("column {col}: cannot read as text: {e}"))
                })?;
                data.insert(col.clone(), raw.map(Value::String).unwrap_or(Value::Null));
            }
            writer.write_line(
                &serde_json::json!({"kind": "row", "table": table.name, "data": data}),
            )?;
            rows += 1;
        }
    }
    tx.commit().await?;

    writer.write_line(&serde_json::json!({"kind": "end", "rows": rows}))?;
    writer.publish()?;
    Ok(manifest)
}

/// Post-restore verification: rows actually in each table, columns the dump
/// had that the target does not, and whether every count matched.
#[derive(Debug)]
pub struct RestoreReport {
    pub manifest: DumpManifest,
    pub restored: BTreeMap<String, u64>,
    pub dropped_columns: BTreeMap<String, Vec<String>>,
    /// Baseline rows initialized when the archive does not supply them.
    pub initialized_tables: BTreeMap<String, u64>,
    /// Old v3 has no acceptance/generation evidence. Never infer acceptance.
    pub missing_member_ban_ownership: bool,
    /// All executable expiry rows made non-executable for reconciliation.
    pub quarantined_unbans: u64,
    /// Legacy `voice_command_roles` rows consumed by the restore-time replay
    /// of the 0469 translation into `voice_access_controls.command_roles`.
    /// Zero when the archive held no legacy restrictions.
    pub translated_voice_command_roles: u64,
    /// Legacy `voice_command_role_members` rows consumed by the same replay.
    pub translated_voice_command_role_members: u64,
    /// Guilds whose creation switch or guild-wide command role the
    /// restore-time replay of the 0470 translation tightened in
    /// `voice_access_controls`, from values only the legacy
    /// `voice_guild_settings` row carried. Zero when the archive proves 0470
    /// was applied or the two stores already agreed.
    pub translated_voice_creation_gates: u64,
    /// `voice_access_controls` rows the 0469/0470 replays inserted for
    /// guilds whose restrictions only the legacy stores held.
    pub voice_access_controls_added: u64,
    /// Guilds the target had purged or queued for a purge, all queued after the
    /// restore whatever the archive held. Retention still asks Discord first.
    pub queued_guild_purges: u64,
    /// Of those, queue rows the archive lacked.
    queue_rows_added: u64,
    erasure_fence_counts: BTreeMap<&'static str, u64>,
    pub ok: bool,
}

impl RestoreReport {
    /// Rows the count check expects in `table` after this restore: the
    /// manifest count, adjusted for rows restore itself initialized or
    /// moved. Retired legacy voice command-role tables are never loaded (and
    /// are cleared if still present on the target), so their expected count is
    /// always zero even for post-0469 v3–v23 archives that carry legacy rows.
    /// The 0469/0470 replays can add `voice_access_controls` guild rows, so
    /// that table legitimately differs from the manifest.
    pub fn expected_count(&self, table: &str) -> u64 {
        let archived = self
            .manifest
            .tables
            .iter()
            .find(|t| t.name == table)
            .map_or(0, |t| t.count);
        match table {
            "voice_command_roles" | "voice_command_role_members" => 0,
            "voice_access_controls" => archived + self.voice_access_controls_added,
            "retention_guild_purge_queue" => archived + self.queue_rows_added,
            _ => self
                .erasure_fence_counts
                .get(table)
                .copied()
                .unwrap_or_else(|| {
                    archived + self.initialized_tables.get(table).copied().unwrap_or(0)
                }),
        }
    }
}

/// Replace the contents of the bot-owned tables with a dump.
///
/// Requires a target without moderation history: overwriting destination
/// evidence could forget a post-backup PUT/DELETE or newer permanent ban.
/// Other bot-owned rows are replaced, not merged; the installed web contract
/// version is preserved. One transaction protects refusal/rollback, and every
/// imported executable expiry is quarantined: snapshot acceptance is historical
/// evidence, not current Discord ownership.
pub async fn restore(pool: &PgPool, in_path: &Path) -> Result<RestoreReport, DbDumpError> {
    let contents: DumpContents = inspect(in_path)?;
    let manifest = contents.manifest;
    let missing = manifest.missing_tables();
    if !missing.is_empty() {
        tracing::warn!(version = manifest.version, tables = ?missing, "old dump lacks tables; restore clears missing data and preserves erasure cutoffs");
    }
    let mut dropped_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut tx = pool.begin().await?;
    let mut target_tables = Vec::new();
    for name in DUMP_TABLES {
        if columns_of(&mut tx, name).await?.is_empty() {
            let count = manifest
                .tables
                .iter()
                .find(|t| t.name == *name)
                .map_or(0, |t| t.count);
            if !OPTIONAL_LEGACY_TABLES.contains(name) || count != 0 {
                return Err(DbDumpError::Refused(format!(
                    "table {name} is absent from target; refusing to lose {count} archived rows — provision the matching schema first"
                )));
            }
        } else {
            target_tables.push(*name);
        }
    }
    let mut cleared_tables = target_tables.clone();
    for &name in CLEARED_EXCLUDED_TABLES {
        // Catalog existence is independent of column visibility: a permission
        // gap must fail on lock/truncate, not silently keep the old rows.
        let exists: bool = sqlx::query_scalar(
            "SELECT to_regclass(format('%I.%I', current_schema(), $1::text)) IS NOT NULL",
        )
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        if exists {
            cleared_tables.push(name);
        }
    }
    cleared_tables.sort_unstable();
    sqlx::query(audited(format!(
        "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
        cleared_tables.join(", ")
    )))
    .execute(&mut *tx)
    .await?;
    let has_history: bool = sqlx::query_scalar(
        "SELECT (to_regclass('moderation_member_bans') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_member_bans))
             OR (to_regclass('moderation_scheduled_unbans') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_scheduled_unbans))
             OR (to_regclass('moderation_audit') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_audit))
             OR (to_regclass('moderation_idempotency') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_idempotency))
             OR (to_regclass('moderation_warnings') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_warnings))
             OR (to_regclass('moderation_channel_executions') IS NOT NULL AND EXISTS (SELECT 1 FROM moderation_channel_executions))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_history {
        return Err(DbDumpError::Refused(
            "destination moderation history exists; restore into a fresh migrated target, preserve the destination and reconcile both histories before enabling moderation".into(),
        ));
    }
    // Check publication separately: unpublished targets can lack the metadata
    // columns, which PostgreSQL would resolve before evaluating a WHERE clause.
    let has_contract_view: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM pg_catalog.pg_class c
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relname = 'contract_meta' AND c.relkind = 'v'
              AND n.nspname::text = CASE WHEN current_schema() = 'public' THEN 'web_v1'
                                        ELSE current_schema() || '_web_v1' END
        )",
    )
    .fetch_one(&mut *tx)
    .await?;
    let installed_contract: Option<String> = if has_contract_view {
        let version =
            sqlx::query_scalar("SELECT contract_version FROM web_contract_meta WHERE singleton")
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| {
                    DbDumpError::Refused(
                        "destination web contract metadata is missing; restore into a fresh migrated target with intact contract metadata".into(),
                    )
                })?;
        Some(version)
    } else {
        None
    };
    // Rows from before a guild purge do not undo it: the guilds this target lists
    // stay listed beside the archive's (migration 0516). Read through JSON, because
    // an older target lacks the column.
    let purged_guilds: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT guild FROM web_contract_meta meta,
             jsonb_array_elements_text(COALESCE(to_jsonb(meta) -> 'purged_guild_ids', '[]')) AS guild",
    )
    .fetch_all(&mut *tx)
    .await?;
    // Removals the target had queued, with their times: the archive may predate them.
    let (pending_guilds, pending_since): (Vec<String>, Vec<String>) =
        sqlx::query_as::<_, (String, String)>(
            "SELECT guild_id, enqueued_at::text FROM retention_guild_purge_queue
             WHERE guild_id ~ '^[0-9]{17,20}$'",
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .unzip();
    let mut suspended = Vec::new();
    for (table, trigger) in [
        ("guild_settings", "trg_guild_settings_revision"),
        (
            "guild_settings_audit",
            "trg_guild_settings_audit_append_only",
        ),
    ] {
        let enabled: Option<(String,)> = sqlx::query_as(
            "SELECT tgenabled::text FROM pg_trigger \
             WHERE tgrelid = to_regclass($1) AND tgname = $2 AND NOT tgisinternal",
        )
        .bind(table)
        .bind(trigger)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((state,)) = enabled {
            sqlx::query(audited(format!(
                "ALTER TABLE {table} DISABLE TRIGGER {trigger}"
            )))
            .execute(&mut *tx)
            .await?;
            suspended.push((table, trigger, state));
        }
    }
    // A single explicit truncate covers all FK dependencies, without CASCADE
    // touching foreign/website tables. No RESTART IDENTITY: that would discard
    // the target's own high-water mark, which the restarts below preserve.
    let mut erasure_fence_counts = BTreeMap::new();
    for &(table, _) in ERASURE_FENCES {
        erasure_fence_counts.insert(table, count_of(&mut tx, table).await? as u64);
        cleared_tables.retain(|name| *name != table);
    }
    let has_waiting = target_tables.contains(&"events")
        && !columns_of(&mut tx, "backfill_cursors").await?.is_empty();
    let waiting: Vec<(String, Option<String>)> = if has_waiting {
        sqlx::query_as(audited(format!(
            "SELECT family, {WAITING_FOR_ROW} FROM backfill_cursors WHERE starts_with(family, 'late-message:')"
        )))
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    sqlx::query(audited(format!("TRUNCATE {}", cleared_tables.join(", "))))
        .execute(&mut *tx)
        .await?;
    if cleared_tables.contains(&"backfill_metadata_daily_counts") {
        sqlx::query("DELETE FROM backfill_cursors WHERE starts_with(family, 'history-metadata:')")
            .execute(&mut *tx)
            .await?;
    }
    if !columns_of(&mut tx, "xp_cooldowns").await?.is_empty() {
        sqlx::query("TRUNCATE xp_cooldowns")
            .execute(&mut *tx)
            .await?;
    }
    if manifest.sequence_marks.is_empty() {
        tracing::warn!(version = manifest.version, "archive carries no sequence marks; allocators resume past the restored rows and the target's own position only");
    }
    let unmarked = manifest.missing_rowless_allocators();
    if !unmarked.is_empty() {
        tracing::warn!(
            version = manifest.version,
            "archive has no position for {}. A fresh target may reuse these ids",
            unmarked.join(", ")
        );
    }
    for (table, column) in ROWLESS_ALLOCATORS {
        let mark = manifest.sequence_mark(table, column);
        let sequences = table_sequences(&mut tx, table).await?;
        match sequences.iter().find(|(name, _)| name == column) {
            Some((_, sequence)) => {
                if !cleared_tables.contains(table) {
                    // The journal survives restore. Block inserts while reading
                    // its current position and restarting the sequence.
                    sqlx::query(audited(format!("LOCK TABLE {table} IN SHARE MODE")))
                        .execute(&mut *tx)
                        .await?;
                }
                restart_sequence(&mut tx, &[(table, column)], sequence, mark).await?;
            }
            None if mark.is_none() => {}
            None => {
                return Err(DbDumpError::Refused(format!(
                    "{table}.{column} is absent from target; refusing to lose its archived position — provision the matching schema first"
                )))
            }
        }
    }
    for &table in &target_tables {
        for (column, sequence) in table_sequences(&mut tx, table).await? {
            if is_destination_owned(table, &column) {
                let sources = [(table, column.as_str())];
                restart_sequence(
                    &mut tx,
                    &sources,
                    &sequence,
                    manifest.sequence_mark(table, &column),
                )
                .await?;
            }
        }
    }

    for name in DUMP_TABLES {
        let Some(table) = manifest.tables.iter().find(|t| t.name == *name) else {
            continue;
        };
        if !is_dump_table(&table.name) {
            return Err(DbDumpError::Refused(format!(
                "manifest table {:?} is not a dump table",
                table.name
            )));
        }
        let empty = Vec::new();
        let rows = contents.buffers.get(&table.name).unwrap_or(&empty);
        if rows.is_empty() {
            continue;
        }
        let target: Vec<(String, String)> = columns_of(&mut tx, &table.name).await?;
        let target_names: Vec<&str> = target.iter().map(|(c, _)| c.as_str()).collect();
        let target_types: BTreeMap<&str, &str> = target
            .iter()
            .map(|(c, t)| (c.as_str(), t.as_str()))
            .collect();
        let kept: Vec<(&String, &str)> = table
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                (
                    c,
                    table
                        .column_types
                        .get(i)
                        .map(String::as_str)
                        .unwrap_or("text"),
                )
            })
            .filter(|(c, _)| {
                target_names.contains(&c.as_str()) && !is_destination_owned(&table.name, c)
            })
            .collect();
        let dropped: Vec<String> = table
            .columns
            .iter()
            .filter(|c| {
                !target_names.contains(&c.as_str()) && !is_destination_owned(&table.name, c)
            })
            .cloned()
            .collect();
        if !dropped.is_empty() {
            dropped_columns.insert(table.name.clone(), dropped);
        }
        if kept.is_empty() {
            return Err(DbDumpError::Refused(format!(
                "{}: no columns in common with the target",
                table.name
            )));
        }

        let quoted = kept
            .iter()
            .map(|(c, _)| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let batch = batch_size_for(kept.len());
        for page in rows.chunks(batch) {
            // Identity GENERATED ALWAYS columns need explicit-value restore too.
            // https://www.postgresql.org/docs/16/sql-insert.html
            let mut sql = format!(
                "INSERT INTO {} ({quoted}) OVERRIDING SYSTEM VALUE VALUES ",
                table.name
            );
            let mut params: Vec<Option<String>> = Vec::with_capacity(page.len() * kept.len());
            let mut placeholders: Vec<String> = Vec::with_capacity(page.len());
            let mut index = 1;
            for row in page {
                let mut tuple = Vec::with_capacity(kept.len());
                for (col, _dump_type) in &kept {
                    let target_type = target_types.get(col.as_str()).copied().unwrap_or("text");
                    tuple.push(format!("${index}::{target_type}"));
                    index += 1;
                    let cell = row.get(*col).ok_or_else(|| {
                        DbDumpError::Refused(format!("{}: missing cell {col}", table.name))
                    })?;
                    params.push(cell_input(
                        cell,
                        target_type,
                        !table.column_types.is_empty(),
                    )?);
                }
                placeholders.push(format!("({})", tuple.join(", ")));
            }
            sql.push_str(&placeholders.join(", "));
            if let Some(&(_, cutoff)) = ERASURE_FENCES.iter().find(|(name, _)| *name == table.name)
            {
                let mut insert = sqlx::query(audited(format!("{sql} ON CONFLICT DO NOTHING")));
                for param in &params {
                    insert = insert.bind(param);
                }
                *erasure_fence_counts.entry(name).or_default() +=
                    insert.execute(&mut *tx).await?.rows_affected();
                sql.push_str(&format!(
                    " ON CONFLICT (guild_id, member_key) DO UPDATE SET {cutoff} = EXCLUDED.{cutoff}
                      WHERE {}.{cutoff} < EXCLUDED.{cutoff}",
                    table.name
                ));
            }
            let mut query = sqlx::query(audited(sql));
            for param in params {
                query = query.bind(param);
            }
            let written = query.execute(&mut *tx).await?.rows_affected();
            if table.name == "event_store" && written != page.len() as u64 {
                return Err(DbDumpError::Refused(
                    "archive has event-store captures for suppressed members".into(),
                ));
            }
        }
    }

    if !waiting.is_empty() {
        let (families, before): (Vec<String>, Vec<Option<String>>) = waiting.into_iter().unzip();
        let dropped = sqlx::query(audited(format!(
            "DELETE FROM backfill_cursors WHERE starts_with(family, 'late-message:') AND NOT EXISTS (
                 SELECT FROM unnest($1::text[], $2::text[]) AS noted (noted_family, noted_row)
                 WHERE noted_family = family AND noted_row = {WAITING_FOR_ROW})"
        )))
        .bind(families)
        .bind(before)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if dropped > 0 {
            tracing::warn!(dropped, "late messages waited for rows that the archive does not have; restore dropped them");
        }
    }

    sqlx::query(
        "UPDATE moderation_scheduled_unbans SET dispatch_uncertain = TRUE
         WHERE state = 'running'
            OR (state = 'quarantined' AND (claim_token IS NOT NULL OR claimed_at IS NOT NULL))",
    )
    .execute(&mut *tx)
    .await?;
    let quarantined_unbans = sqlx::query(
        "UPDATE moderation_scheduled_unbans AS job SET state = 'quarantined'
         WHERE job.state IN ('staged', 'pending', 'running')",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let archive_fenced = manifest
        .tables
        .iter()
        .find(|table| table.name == "scheduled_messages")
        .is_some_and(|table| table.columns.iter().any(|c| c == "delivery_uncertain"));
    if !archive_fenced
        && columns_of(&mut tx, "scheduled_messages")
            .await?
            .iter()
            .any(|(name, _)| name == "delivery_uncertain")
    {
        sqlx::query(
            "UPDATE scheduled_messages SET delivery_uncertain = TRUE
              WHERE occurrence_nonce IS NOT NULL OR claim_token IS NOT NULL",
        )
        .execute(&mut *tx)
        .await?;
    }

    // Pre-0469 archives hold per-command voice restrictions only in the
    // legacy voice_command_roles tables. Since 0469 the command gate reads
    // only voice_access_controls.command_roles, so restoring the legacy rows
    // as they are would silently leave those restrictions unenforced.
    // Replay the 0469 translation from the archived legacy rows, like the
    // 0142 backfill above: same recognised-command filter (the live
    // VOICE_COMMANDS the gate accepts, frozen identically in 0469) and same
    // merge rule (a command already restricted in voice_access_controls
    // keeps its enforced role list; a legacy-only command is added, an empty
    // member list landing as deny-every-non-admin). Unknown legacy command
    // names are dropped, as in 0469. The translation reads the archive
    // buffers directly, so it runs even after the legacy tables are dropped
    // (#1934); targets where those tables still exist are cleared via
    // CLEARED_EXCLUDED_TABLES above. Targets predating voice_access_controls
    // fail the column guard and take no translation.
    //
    // Only a source that had not applied 0469 holds authoritative
    // restrictions in the legacy tables. After 0469, /import mirrors its
    // restrictions into both stores but /access updates only the gate's, so
    // a post-0469 archive can carry a legacy row for a restriction an admin
    // has since lifted; replaying it would resurrect that restriction.
    // Archives proving 0469 was applied therefore skip this replay. Archives
    // without recorded evidence predate the evidence field and replay
    // fail-closed; the report names the translated counts.
    let archive_pre_voice_authority = !manifest.applied_cutover(469);
    let mut translated_voice_command_roles = 0;
    let mut translated_voice_command_role_members = 0;
    let mut voice_access_controls_added = 0;
    let has_columns = |columns: &[(String, String)], names: &[&str]| {
        names
            .iter()
            .all(|name| columns.iter().any(|(column, _)| column == name))
    };
    if archive_pre_voice_authority
        && has_columns(
            &columns_of(&mut tx, "voice_access_controls").await?,
            &["guild_id", "command_roles"],
        )
    {
        let legacy_roles = contents
            .buffers
            .get("voice_command_roles")
            .map_or(&[][..], Vec::as_slice);
        let legacy_members = contents
            .buffers
            .get("voice_command_role_members")
            .map_or(&[][..], Vec::as_slice);
        if !legacy_roles.is_empty() || !legacy_members.is_empty() {
            let controls_before = count_of(&mut tx, "voice_access_controls").await?;
            for (guild_id, command_roles) in
                legacy_voice_command_roles(legacy_roles, legacy_members)?
            {
                sqlx::query(
                    "INSERT INTO voice_access_controls (guild_id, command_roles)
                     VALUES ($1, $2::jsonb)
                     ON CONFLICT (guild_id) DO UPDATE
                       SET command_roles = EXCLUDED.command_roles || voice_access_controls.command_roles",
                )
                .bind(guild_id)
                .bind(command_roles.to_string())
                .execute(&mut *tx)
                .await?;
            }
            voice_access_controls_added =
                (count_of(&mut tx, "voice_access_controls").await? - controls_before) as u64;
            translated_voice_command_roles = legacy_roles.len() as u64;
            translated_voice_command_role_members = legacy_members.len() as u64;
        }
    }

    // Pre-0470 archives can hold the guild creation switch and guild-wide
    // command role only in voice_guild_settings (/import, 0229). Since 0470
    // the runtime gates read only voice_access_controls.room_creation_enabled
    // and required_role_id, so restoring a disagreeing pair as archived
    // would leave the imported switch and role silently unenforced. Replay
    // the 0470 translation, in migration order after the 0469 one above:
    // same tighten-only merge (creation stays off if either store says off;
    // a role already enforced wins over the imported one) and the same
    // mirror sync back to voice_guild_settings, leading-zero guard included,
    // so the previous binary's /export after a backout shows what is
    // enforced. Two differences from the migration file, neither of which
    // changes the enforced outcome: only settings rows that can tighten
    // (creation off, or a role present) merge, because a missing
    // voice_access_controls row already means the permissive defaults; and
    // there are no per-guild advisory locks, because restore already holds
    // ACCESS EXCLUSIVE locks on the replaced tables, so no /access save from
    // a still-running previous binary can race the merge. Targets predating
    // either store fail the column guards and take no translation.
    //
    // The evidence gate is 0469's, one migration later: only a source that
    // had not applied 0470 holds authoritative switch/role values in
    // voice_guild_settings. After 0470 those columns are a mirror /access
    // does not keep current, so a post-0470 archive can carry a switch or
    // role an admin has since lifted; replaying it would resurrect that
    // gate. Archives proving 0470 was applied therefore restore both voice
    // stores verbatim. Archives without recorded evidence predate the
    // evidence field and replay fail-closed; the report names how many
    // guilds the replay tightened.
    let mut translated_voice_creation_gates = 0;
    if !manifest.applied_cutover(470)
        && has_columns(
            &columns_of(&mut tx, "voice_guild_settings").await?,
            &["guild_id", "creation_enabled", "command_role_id"],
        )
        && has_columns(
            &columns_of(&mut tx, "voice_access_controls").await?,
            &["guild_id", "room_creation_enabled", "required_role_id"],
        )
        && count_of(&mut tx, "voice_guild_settings").await? > 0
    {
        let (tightened,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM voice_guild_settings s \
              LEFT JOIN voice_access_controls a ON a.guild_id = s.guild_id \
             WHERE (NOT s.creation_enabled OR s.command_role_id IS NOT NULL) \
               AND (a.guild_id IS NULL \
                 OR (a.room_creation_enabled AND NOT s.creation_enabled) \
                 OR (a.required_role_id IS NULL AND s.command_role_id IS NOT NULL))",
        )
        .fetch_one(&mut *tx)
        .await?;
        translated_voice_creation_gates = tightened as u64;
        let controls_before = count_of(&mut tx, "voice_access_controls").await?;
        sqlx::query(
            "INSERT INTO voice_access_controls (guild_id, room_creation_enabled, required_role_id) \
             SELECT guild_id, creation_enabled, command_role_id \
               FROM voice_guild_settings \
              WHERE NOT creation_enabled OR command_role_id IS NOT NULL \
             ON CONFLICT (guild_id) DO UPDATE \
               SET room_creation_enabled = \
                     voice_access_controls.room_creation_enabled AND EXCLUDED.room_creation_enabled, \
                   required_role_id = \
                     COALESCE(voice_access_controls.required_role_id, EXCLUDED.required_role_id)",
        )
        .execute(&mut *tx)
        .await?;
        voice_access_controls_added +=
            (count_of(&mut tx, "voice_access_controls").await? - controls_before) as u64;
        sqlx::query(
            "UPDATE voice_guild_settings s \
                SET creation_enabled = a.room_creation_enabled, \
                    command_role_id = a.required_role_id \
               FROM voice_access_controls a \
              WHERE a.guild_id = s.guild_id \
                AND (a.required_role_id IS NULL OR a.required_role_id NOT LIKE '0%')",
        )
        .execute(&mut *tx)
        .await?;
    }

    let mut initialized_tables = BTreeMap::new();
    if let Some(version) = installed_contract {
        if !manifest
            .tables
            .iter()
            .any(|t| t.name == "web_contract_meta" && t.count > 0)
        {
            initialized_tables.insert("web_contract_meta".to_owned(), 1);
        }
        sqlx::query(
            "INSERT INTO web_contract_meta (singleton, contract_version) VALUES (TRUE, $1)
             ON CONFLICT (singleton) DO UPDATE SET contract_version = EXCLUDED.contract_version",
        )
        .bind(version)
        .execute(&mut *tx)
        .await?;
    }

    // The archive may be older than any purge or removal the target knows, whether or
    // not the archive lists the guild too: a guild can return, be backed up, then leave
    // and be purged again. Queue every one. The target's own queue time wins over the
    // archive's, so a deadline keeps running; a guild only listed keeps any archived
    // time. The bot's retention deletes the rows once Discord confirms the bot is out,
    // holds them while that is unknown, and the gateway cancels the purge of a guild the
    // bot is in. The list alone never purges.
    let pending: Vec<bool> = sqlx::query_scalar(
        "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
         SELECT guild, since::timestamptz FROM unnest($1::text[], $2::text[]) AS p(guild, since)
         ON CONFLICT (guild_id) DO UPDATE SET enqueued_at = EXCLUDED.enqueued_at
         RETURNING xmax = 0",
    )
    .bind(&pending_guilds)
    .bind(&pending_since)
    .fetch_all(&mut *tx)
    .await?;
    let listed: Vec<bool> = sqlx::query_scalar(
        "INSERT INTO retention_guild_purge_queue (guild_id)
         SELECT guild FROM unnest($1::text[]) AS listed(guild)
         ON CONFLICT (guild_id) DO NOTHING
         RETURNING xmax = 0",
    )
    .bind(&purged_guilds)
    .fetch_all(&mut *tx)
    .await?;
    let queue_rows_added = pending
        .iter()
        .chain(&listed)
        .filter(|&&added| added)
        .count() as u64;
    let mut queued: Vec<&String> = pending_guilds.iter().chain(&purged_guilds).collect();
    queued.sort();
    queued.dedup();
    let queued_guild_purges = queued.len() as u64;
    if !purged_guilds.is_empty() {
        let kept = sqlx::query(
            "UPDATE web_contract_meta
             SET purged_guild_ids = ARRAY(SELECT DISTINCT unnest(purged_guild_ids || $1::text[]) ORDER BY 1)
             WHERE singleton",
        )
        .bind(&purged_guilds)
        .execute(&mut *tx)
        .await?;
        if kept.rows_affected() != 1 {
            return Err(DbDumpError::Refused(
                "the target lists purged guilds, and the restore left no web contract row to keep them in".into(),
            ));
        }
    }

    if missing.contains(&"guild_settings_revision") {
        let columns = columns_of(&mut tx, "guild_settings_revision").await?;
        if columns.iter().any(|(name, _)| name == "singleton")
            && columns.iter().any(|(name, _)| name == "revision")
        {
            sqlx::query(
                "INSERT INTO guild_settings_revision (singleton, revision) VALUES (TRUE, 0)",
            )
            .execute(&mut *tx)
            .await?;
            initialized_tables.insert("guild_settings_revision".to_owned(), 1);
        }
    }

    // Preserve origin/always/replica/disabled modes, not just enabled vs disabled.
    // https://www.postgresql.org/docs/16/catalog-pg-trigger.html
    for (table, trigger, state) in suspended {
        let action = match state.as_str() {
            "O" => "ENABLE",
            "A" => "ENABLE ALWAYS",
            "R" => "ENABLE REPLICA",
            "D" => "DISABLE",
            _ => return Err(DbDumpError::Refused("unknown trigger state".to_owned())),
        };
        sqlx::query(audited(format!(
            "ALTER TABLE {table} {action} TRIGGER {trigger}"
        )))
        .execute(&mut *tx)
        .await?;
    }

    let has_retry_generation = columns_of(&mut tx, "moderation_scheduled_unbans")
        .await?
        .iter()
        .any(|(name, _)| name == "retry_generation");
    for &table in &target_tables {
        for (column, sequence) in table_sequences(&mut tx, table).await? {
            if is_destination_owned(table, &column) {
                continue;
            }
            let mut sources = vec![(table, column.as_str())];
            if table == "moderation_member_bans" && column == "generation" && has_retry_generation {
                sources.push(("moderation_scheduled_unbans", "retry_generation"));
            }
            restart_sequence(
                &mut tx,
                &sources,
                &sequence,
                manifest.sequence_mark(table, &column),
            )
            .await?;
        }
    }
    end_stay_proofs(&mut tx).await?;
    tx.commit().await?;

    let missing_member_ban_ownership = !manifest
        .tables
        .iter()
        .any(|table| table.name == "moderation_member_bans");
    let mut report = RestoreReport {
        manifest,
        restored: BTreeMap::new(),
        dropped_columns,
        initialized_tables,
        missing_member_ban_ownership,
        quarantined_unbans,
        translated_voice_command_roles,
        translated_voice_command_role_members,
        translated_voice_creation_gates,
        voice_access_controls_added,
        queued_guild_purges,
        queue_rows_added,
        erasure_fence_counts,
        ok: true,
    };
    for table in &target_tables {
        let row: (i64,) = sqlx::query_as(audited(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await?;
        let count = row.0 as u64;
        if count != report.expected_count(table) {
            report.ok = false;
        }
        report.restored.insert((*table).to_owned(), count);
    }
    Ok(report)
}

/// End the proof of every stay, also in the queued welcomes and goodbyes. A
/// restore or import can bring back the record of a member who was erased or
/// opted out since, and nothing in the record says so. Discord may also send their
/// join again into a session that is brought back, so no checkpoint stays trusted.
pub async fn end_stay_proofs(tx: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    for (table, column, statement) in [
        (
            "members",
            "stay_proven",
            "UPDATE members SET stay_proven = NULL WHERE stay_proven",
        ),
        // As text, because a payload that opens with a send marker has to keep it.
        (
            "gateway_onboarding_jobs",
            "payload",
            r#"UPDATE gateway_onboarding_jobs
               SET payload = regexp_replace(payload, ',"proven_join_ms":[0-9]+', '')
               WHERE payload LIKE '%"proven_join_ms"%'"#,
        ),
        (
            "gateway_sessions",
            "verified_checkpoint",
            "UPDATE gateway_sessions SET verified_checkpoint = NULL",
        ),
        ("gateway_starts", "singleton", "DELETE FROM gateway_starts"),
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_attribute
                            WHERE attrelid = to_regclass($1) AND attname = $2)",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&mut *tx)
        .await?;
        if exists {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
    }
    Ok(())
}

/// The 0469 translation over archived legacy rows: per guild, a JSON object
/// of recognised command -> role ids in canonical order (numeric: shorter id
/// first, then bytewise). Driven by `voice_command_roles` like the migration:
/// a member row without a matching command row moves nothing, a command with
/// no member rows lands as an empty list, and names outside the gate's
/// `VOICE_COMMANDS` vocabulary are dropped.
fn legacy_voice_command_roles(
    roles: &[Map<String, Value>],
    members: &[Map<String, Value>],
) -> Result<BTreeMap<String, Value>, DbDumpError> {
    fn text<'a>(
        row: &'a Map<String, Value>,
        table: &str,
        column: &str,
    ) -> Result<&'a str, DbDumpError> {
        row.get(column).and_then(Value::as_str).ok_or_else(|| {
            DbDumpError::Refused(format!(
                "{table}: legacy voice command row has no text {column}"
            ))
        })
    }
    fn snowflake<'a>(id: &'a str, table: &str, column: &str) -> Result<&'a str, DbDumpError> {
        if id.starts_with('0')
            || !id.bytes().all(|c| c.is_ascii_digit())
            || !id.parse::<u64>().is_ok_and(|n| n > 0)
        {
            return Err(DbDumpError::Refused(format!(
                "{table}: legacy voice command row has a non-snowflake {column}"
            )));
        }
        Ok(id)
    }
    let mut roles_by_command: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
    for row in roles {
        let command = text(row, "voice_command_roles", "command")?;
        if crate::voice_access::VOICE_COMMANDS.contains(&command) {
            roles_by_command.insert(
                (
                    snowflake(
                        text(row, "voice_command_roles", "guild_id")?,
                        "voice_command_roles",
                        "guild_id",
                    )?,
                    command,
                ),
                Vec::new(),
            );
        }
    }
    for row in members {
        let key = (
            text(row, "voice_command_role_members", "guild_id")?,
            text(row, "voice_command_role_members", "command")?,
        );
        if let Some(role_ids) = roles_by_command.get_mut(&key) {
            let role = text(row, "voice_command_role_members", "role_id")?;
            role_ids.push(snowflake(role, "voice_command_role_members", "role_id")?);
        }
    }
    let mut guilds: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for ((guild_id, command), mut role_ids) in roles_by_command {
        role_ids.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        role_ids.dedup();
        guilds
            .entry(guild_id.to_owned())
            .or_default()
            .insert(command.to_owned(), serde_json::json!(role_ids));
    }
    Ok(guilds
        .into_iter()
        .map(|(guild_id, commands)| (guild_id, Value::Object(commands)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_row(cells: &[(&str, &str)]) -> Map<String, Value> {
        cells
            .iter()
            .map(|(column, value)| ((*column).to_owned(), Value::String((*value).to_owned())))
            .collect()
    }

    #[test]
    fn legacy_translation_matches_the_0469_merge_inputs() {
        let roles = [
            legacy_row(&[("guild_id", "1"), ("command", "kick")]),
            legacy_row(&[("guild_id", "1"), ("command", "limit")]),
            legacy_row(&[("guild_id", "1"), ("command", "notavoicecommand")]),
            legacy_row(&[("guild_id", "3"), ("command", "private")]),
            legacy_row(&[("guild_id", "9"), ("command", "retired")]),
        ];
        let members = [
            legacy_row(&[("guild_id", "1"), ("command", "kick"), ("role_id", "2010")]),
            legacy_row(&[("guild_id", "1"), ("command", "kick"), ("role_id", "201")]),
            legacy_row(&[("guild_id", "1"), ("command", "kick"), ("role_id", "201")]),
            legacy_row(&[
                ("guild_id", "1"),
                ("command", "notavoicecommand"),
                ("role_id", "7"),
            ]),
            legacy_row(&[("guild_id", "3"), ("command", "private"), ("role_id", "44")]),
            legacy_row(&[("guild_id", "5"), ("command", "kick"), ("role_id", "8")]),
        ];
        let translated = legacy_voice_command_roles(&roles, &members).unwrap();
        assert_eq!(
            translated,
            BTreeMap::from([
                (
                    "1".to_owned(),
                    serde_json::json!({"kick": ["201", "2010"], "limit": []}),
                ),
                ("3".to_owned(), serde_json::json!({"private": ["44"]})),
            ])
        );
    }

    #[test]
    fn legacy_translation_refuses_ids_the_gate_would_reject() {
        for bad in ["0", "012", "+5", "abc", "18446744073709551616", ""] {
            let guild = [legacy_row(&[("guild_id", bad), ("command", "kick")])];
            assert!(legacy_voice_command_roles(&guild, &[]).is_err(), "{bad:?}");
            let roles = [legacy_row(&[("guild_id", "1"), ("command", "kick")])];
            let member = legacy_row(&[("guild_id", "1"), ("command", "kick"), ("role_id", bad)]);
            assert!(
                legacy_voice_command_roles(&roles, &[member]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn legacy_translation_refuses_rows_without_text_cells() {
        let bad_role = [legacy_row(&[("guild_id", "1")])];
        assert!(legacy_voice_command_roles(&bad_role, &[]).is_err());
        let roles = [legacy_row(&[("guild_id", "1"), ("command", "kick")])];
        let mut bad_member = legacy_row(&[("guild_id", "1"), ("command", "kick")]);
        bad_member.insert("role_id".to_owned(), Value::Null);
        assert!(legacy_voice_command_roles(&roles, &[bad_member]).is_err());
        assert!(legacy_voice_command_roles(&[], &[]).unwrap().is_empty());
    }

    #[test]
    fn expected_count_is_zero_for_retired_voice_command_role_tables() {
        let report = RestoreReport {
            manifest: DumpManifest {
                kind: "manifest".to_owned(),
                version: 23,
                created_at: "2026-12-29T00:00:00Z".to_owned(),
                tables: vec![
                    DumpTableInfo {
                        name: "voice_command_roles".to_owned(),
                        columns: vec!["guild_id".to_owned(), "command".to_owned()],
                        column_types: vec!["text".to_owned(), "text".to_owned()],
                        count: 4,
                    },
                    DumpTableInfo {
                        name: "voice_command_role_members".to_owned(),
                        columns: vec![
                            "guild_id".to_owned(),
                            "command".to_owned(),
                            "role_id".to_owned(),
                        ],
                        column_types: vec!["text".to_owned(), "text".to_owned(), "text".to_owned()],
                        count: 3,
                    },
                ],
                events_sequence: 0,
                schema_migrations: Vec::new(),
                cutover_migrations: vec![469],
                sequence_marks: Vec::new(),
            },
            restored: BTreeMap::new(),
            dropped_columns: BTreeMap::new(),
            initialized_tables: BTreeMap::new(),
            missing_member_ban_ownership: false,
            quarantined_unbans: 0,
            translated_voice_command_roles: 0,
            translated_voice_command_role_members: 0,
            translated_voice_creation_gates: 0,
            voice_access_controls_added: 0,
            queued_guild_purges: 0,
            queue_rows_added: 0,
            erasure_fence_counts: BTreeMap::new(),
            ok: true,
        };
        assert_eq!(report.expected_count("voice_command_roles"), 0);
        assert_eq!(report.expected_count("voice_command_role_members"), 0);
    }
}
