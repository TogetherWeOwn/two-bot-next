//! Reverse import for rollback-delta exports (TOG-29726).
//!
//! [`crate::rollback_delta::export_delta`] measures the post-`T_f` Next-window
//! delta and writes it as NDJSON (`{"table": ..., "row": ...}` per line). This
//! module replays such a file into a target database: the `rollback-delta
//! import` subcommand's file validation, row-count plan and single-transaction
//! apply.
//!
//! Safety shape (mirrors `legacy_copy`): the default is a dry run that never
//! opens a database — the plan is computed from the file alone. `--apply`
//! prints the same plan with `"mode": "apply"` before any mutation and
//! requires the live-target opt-in (`--allow-live-target`, enforced via
//! [`crate::legacy_copy::options::guarded_target`]) before connecting. File
//! validation (malformed lines, unknown tables, per-table row-cap overruns)
//! runs offline and refuses before any write. The apply itself runs inside
//! one transaction, so a late failure rolls back instead of half-importing.
//!
//! Rows are written with `jsonb_populate_record`, which maps the exported
//! `to_jsonb` object back onto the table's columns by name (unknown keys are
//! ignored, missing keys become NULL). Rows replay in backup
//! [`two_bot_core::backup::DUMP_TABLES`] restore order (parents before
//! children), stably, so a file listing a child before its parent still
//! applies. Keyed inserts use bare `ON CONFLICT DO NOTHING`, so re-running an
//! identical import is idempotent: conflicting rows keep their existing
//! values and are reported as skipped, never silently applied. The one keyless
//! exportable table (`member_erasure_audit`, no primary or unique key, so
//! `ON CONFLICT` can never fire) inserts only when no identical row exists
//! (`WHERE NOT EXISTS` on the full row), so its re-run is a skip, not a
//! duplicate. Owned serial sequences for imported tables advance past the
//! imported maxima in the same transaction. Skipped rows are classified by a
//! primary-keyed containment check (`target @> incoming` on the conflicting
//! row only, inside a UTC-pinned transaction, destination-owned columns such
//! as `guild_settings.cas_version` excluded from both sides): an identical
//! row is an idempotent re-run, while a skipped row with no identical match
//! is divergent (a pre-existing row with different values keeps the target
//! values). Before that check, two kinds of rows take earlier times from the
//! file: a stored milestone and a member's first and third message and first
//! voice visit, see `settle_milestones`. Members who were erased or opted out
//! around the rollback are compared first, see `rollback_erasures`: that can
//! delete rows of the target, leave rows of the file out or refuse the import, and
//! an older erasure fence takes the later time. It also ends the opt-out of a member
//! who opted in again after the backup, and stores what a receipt shows although the
//! file lacks its row. Rows that it leaves out are counted apart from divergent ones.
//! Divergent rows are reported per table with
//! their keys and fail the CLI (exit 3) unless `--acknowledge-divergent` is passed.
//! `lfg_roles` has no timestamp column but round-trips as a parent join: the
//! exporter emits the roles of every exported `lfg_posts` row, so a post-freeze
//! post imports with its roles and signups instead of aborting on the missing
//! parent.

use std::collections::BTreeMap;

use sqlx::{Executor, PgConnection, PgPool};
use thiserror::Error;
use two_bot_core::backup::dump::{end_stay_proofs, ERASURE_FENCES, WAITING_FOR_ROW};
use two_bot_core::backup::dump_file::{
    is_canonical_tombstone_timestamp, DESTINATION_OWNED_COLUMNS,
};
use two_bot_core::backup::DUMP_TABLES;
use two_bot_core::member_moderation::ERASED_UNBAN_REASON;

use crate::member_erasure::plan;
use crate::privacy::{lock_tables, CHOICE_TABLES};
use crate::rollback_delta::{
    TableMeasure, MAX_EXPORT_ROWS_PER_TABLE, PARENT_JOINED_TABLES, TABLE_SPECS,
};
use crate::rollback_erasures::{
    receipt_row, rows_of_notes, tables, Erasures, INSERT_OPT_OUT_RECEIPT, NOTES,
    OPT_OUT_RECEIPT_KEY,
};

/// Plan format version, bumped only for breaking JSON changes.
pub const IMPORT_PLAN_VERSION: u32 = 1;

/// Maximum bytes for one NDJSON import line: 1 MiB. The file cap
/// ([`crate::rollback_delta::MAX_EXPORT_BYTES`]) bounds the whole file but
/// cannot refuse one huge line in an otherwise
/// small file, so the row path enforces this per-line bound first; real
/// export lines are hundreds of bytes.
pub const MAX_IMPORT_LINE_BYTES: usize = 1024 * 1024;

/// One validated export line: the target table and its full row object.
#[derive(Debug, Clone)]
pub struct ImportRow {
    pub table: String,
    pub row: serde_json::Value,
}

/// File-validation failure. Each variant names its class on purpose: the CLI
/// surfaces these messages on stderr with exit 2 before any write.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ImportError {
    /// A line is not a `{"table", "row"}` object with an object row.
    #[error("malformed import file at line {line}: expected a {{\"table\", \"row\"}} object with an object row")]
    Malformed { line: usize },
    /// A table the exporter cannot emit (not a measured rollback-delta table).
    #[error("unknown table '{table}': not a table rollback-delta export can emit")]
    UnknownTable { table: String },
    /// More rows for one table than the exporter ever writes per table.
    #[error("row cap exceeded for table '{table}': more than {MAX_EXPORT_ROWS_PER_TABLE} rows")]
    RowCap { table: String },
    /// One NDJSON line exceeds the per-line bound.
    #[error("import line {line} exceeds the 1 MiB line limit ({len} bytes)")]
    LineTooLong { line: usize, len: usize },
    /// Tombstones use fixed-width UTC TEXT for chronological comparisons.
    #[error("scheduled_events_tombstone row requires canonical millisecond UTC deleted_at")]
    InvalidTombstoneTimestamp,
}

/// Apply-time failure. Database details are withheld; the CLI prints only
/// these redacted messages. The constraint variant names only the failing
/// table and constraint (both static database identifiers), never URLs or row
/// values, so the operator can bisect the NDJSON without a blind retry.
#[derive(Debug, Error)]
pub enum ImportApplyError {
    #[error("database error (details omitted)")]
    Database(#[from] sqlx::Error),
    #[error("import into '{table}' violates {constraint} (parent row missing or already changed)")]
    ConstraintViolation { table: String, constraint: String },
    #[error("invalid table name in validated import")]
    InvalidTable(String),
    /// Server and member. See `rollback_erasures`.
    #[error(
        "nothing was imported: these members were erased or opted out on the live database, but this \
         one has older and newer rows of them, or the bot already ran here: {}. Restore the backup into \
         an empty database and import before the bot starts",
        named(members)
    )]
    MixedMembers { members: Vec<(String, String)> },
    /// Server and member. See `rollback_erasures`.
    #[error(
        "nothing was imported: these members opted in again on the live database after the backup, but \
         they are opted out here, and the bot already ran here, so they may have asked for that again: {}. \
         Restore the backup into an empty database and import before the bot starts",
        named(members)
    )]
    OptInAfterBotRan { members: Vec<(String, String)> },
    #[error("scheduled_events_tombstone row requires canonical millisecond UTC deleted_at")]
    InvalidTombstoneTimestamp,
}

fn named(members: &[(String, String)]) -> String {
    let named: Vec<String> = members
        .iter()
        .map(|(guild, member)| format!("guild_id={guild} member_id={member}"))
        .collect();
    named.join(", ")
}

/// True when the exporter can emit rows for `table`: a measured table (one
/// with timestamp columns) or a [`PARENT_JOINED_TABLES`] parent (emitted only
/// alongside its exported parent), never any other unmeasurable or absent one.
#[must_use]
pub fn is_exportable_table(table: &str) -> bool {
    if PARENT_JOINED_TABLES.contains(&table) {
        return true;
    }
    TABLE_SPECS
        .iter()
        .any(|spec| spec.table == table && matches!(spec.measure, TableMeasure::Columns(_)))
}

/// Quote a validated table name. Names reaching the apply path come from
/// [`parse_import`], which already restricts them to [`is_exportable_table`]
/// (compile-time-known constants); this is defense in depth, mirroring
/// `rollback_delta`'s quoting.
fn quote(name: &str) -> Result<String, ImportApplyError> {
    if name.len() > 63
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || !name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
    {
        return Err(ImportApplyError::InvalidTable(name.to_owned()));
    }
    Ok(format!("\"{name}\""))
}

/// Validate a whole export file offline: every line must be a
/// `{"table", "row"}` object with an object row, every table must be one the
/// exporter can emit, and no table may exceed
/// [`MAX_EXPORT_ROWS_PER_TABLE`] rows. Blank lines are skipped (the exporter
/// terminates every line, including the last, with `\n`); line numbers are
/// physical 1-based file lines. No line may exceed
/// [`MAX_IMPORT_LINE_BYTES`]. Returns the rows in file order.
pub fn parse_import(contents: &str) -> Result<Vec<ImportRow>, ImportError> {
    let mut rows = Vec::new();
    let mut per_table: BTreeMap<String, u64> = BTreeMap::new();
    for (index, line) in contents.lines().enumerate() {
        let line_no = index + 1;
        if line.len() > MAX_IMPORT_LINE_BYTES {
            return Err(ImportError::LineTooLong {
                line: line_no,
                len: line.len(),
            });
        }
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|_| ImportError::Malformed { line: line_no })?;
        let table = value
            .get("table")
            .and_then(serde_json::Value::as_str)
            .ok_or(ImportError::Malformed { line: line_no })?;
        let row = value
            .get("row")
            .filter(|row| row.is_object())
            .ok_or(ImportError::Malformed { line: line_no })?;
        if !is_exportable_table(table) {
            return Err(ImportError::UnknownTable {
                table: table.to_owned(),
            });
        }
        if table == "scheduled_events_tombstone"
            && !is_canonical_tombstone_timestamp(row.get("deleted_at"))
        {
            return Err(ImportError::InvalidTombstoneTimestamp);
        }
        let count = per_table.entry(table.to_owned()).or_insert(0);
        *count += 1;
        if *count > MAX_EXPORT_ROWS_PER_TABLE {
            return Err(ImportError::RowCap {
                table: table.to_owned(),
            });
        }
        rows.push(ImportRow {
            table: table.to_owned(),
            row: row.clone(),
        });
    }
    Ok(rows)
}

/// The row-count plan printed before any mutation: `{"version": 1, "mode":
/// ..., "tables": [{"table", "rows"}], "total_rows"}`. Only tables with at
/// least one row appear, in first-seen file order.
#[must_use]
pub fn import_plan(mode: &str, rows: &[ImportRow]) -> serde_json::Value {
    let mut per_table: Vec<(String, u64)> = Vec::new();
    for row in rows {
        match per_table.iter_mut().find(|(table, _)| *table == row.table) {
            Some((_, count)) => *count += 1,
            None => per_table.push((row.table.clone(), 1)),
        }
    }
    let total_rows: u64 = per_table.iter().map(|(_, count)| count).sum();
    serde_json::json!({
        "version": IMPORT_PLAN_VERSION,
        "mode": mode,
        "tables": per_table
            .iter()
            .map(|(table, count)| serde_json::json!({"table": table, "rows": count}))
            .collect::<Vec<_>>(),
        "total_rows": total_rows,
    })
}

/// Per-table apply counts, in first-seen apply order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableOutcome {
    pub table: String,
    pub inserted: u64,
    pub skipped: u64,
    pub left_out: u64,
    pub divergent: u64,
}

/// Outcome of [`apply_import`]: rows actually inserted vs rows skipped as
/// already present (keyed `ON CONFLICT DO NOTHING`, keyless `WHERE NOT EXISTS`
/// on the identical row). `inserted + skipped + left_out` is always
/// the number of import rows processed. `divergent` is the subset of skipped
/// rows with no identical match in the target (`target @> incoming` fails,
/// destination-owned columns excluded):
/// a first run that drops updates vs an identical re-run. It also counts the
/// members who are still opted out, but not in the file. `divergent_keys`
/// names up to [`MAX_DIVERGENT_KEYS`] `table:key` entries for the runbook's
/// manual-reconciliation list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub inserted: u64,
    pub skipped: u64,
    /// Rows that were not taken, because their member was erased or opted out here since
    /// the file, or took that opt-out back here. Nobody has to reconcile them.
    pub left_out: u64,
    pub divergent: u64,
    /// Stored milestones that moved to the earlier message of the live row. A
    /// subset of `skipped`.
    pub moved: u64,
    /// Rows that the target lost, because the live database removed their member
    /// after the backup, see `rollback_erasures`.
    pub erased: u64,
    /// Opt-outs that ended, because the member opted in again on the live database
    /// after the backup.
    pub opted_in: u64,
    pub per_table: Vec<TableOutcome>,
    pub divergent_keys: Vec<String>,
}

/// Milestones that only ever move to an earlier message or visit, see
/// [`crate::db::record_earliest`].
const MOVING_MILESTONES: [&str; 4] = [
    "first_message",
    "second_message",
    "third_message",
    "first_voice_session",
];

/// Cap on reported divergent keys: the count is always exact, only the key
/// list is bounded so a wide rollback cannot flood operator output.
pub const MAX_DIVERGENT_KEYS: usize = 50;

impl ApplyOutcome {
    /// Total rows processed.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.inserted + self.skipped + self.left_out
    }
}

/// Best-effort human key for a divergent row: stable identifiers first, then a
/// truncated JSON snapshot. Only static column names and row values the
/// operator already holds in the export file; never connection details.
#[must_use]
pub fn row_key_hint(row: &serde_json::Value) -> String {
    let str_field = |name: &str| row.get(name).and_then(serde_json::Value::as_str);
    if let Some(field) = row.get("id") {
        if let Some(id) = field.as_str() {
            return format!("id={id}");
        }
        if field.is_number() {
            return format!("id={field}");
        }
    }
    match (
        str_field("lfg_id"),
        str_field("user_id"),
        str_field("role_key"),
    ) {
        (Some(lfg), Some(user), _) => return format!("lfg_id={lfg} user_id={user}"),
        (Some(lfg), None, Some(role)) => return format!("lfg_id={lfg} role_key={role}"),
        _ => {}
    }
    if let (Some(g), Some(m)) = (str_field("guild_id"), str_field("member_id")) {
        return format!("guild_id={g} member_id={m}");
    }
    if let Some(family) = str_field("family") {
        return format!("family={family}");
    }
    if let Some(ticket) = str_field("ticket_id") {
        return format!("ticket_id={ticket}");
    }
    if let (Some(g), Some(c)) = (str_field("guild_id"), str_field("channel_id")) {
        return format!("guild_id={g} channel_id={c}");
    }
    if let Some(g) = str_field("guild_id") {
        return format!("guild_id={g}");
    }
    let flat = serde_json::to_string(row).unwrap_or_default();
    let flat: String = flat.chars().filter(|c| !c.is_whitespace()).collect();
    flat.chars().take(80).collect()
}

/// Restore rank of an exportable table: its position in the backup
/// [`DUMP_TABLES`] order (parents before children). Tables outside the
/// allowlist sort last.
#[must_use]
pub fn import_table_order(table: &str) -> usize {
    DUMP_TABLES
        .iter()
        .position(|t| *t == table)
        .unwrap_or(usize::MAX)
}

/// Rows in FK-safe apply order: a stable sort by [`import_table_order`], so
/// file order is preserved among rows for the same table.
#[must_use]
pub fn ordered_rows(rows: &[ImportRow]) -> Vec<&ImportRow> {
    let mut ordered: Vec<&ImportRow> = rows.iter().collect();
    ordered.sort_by_key(|row| import_table_order(&row.table));
    ordered
}

/// Primary-key columns of `table` in index order, via `pg_index`. Empty when
/// the table has no primary key or is absent from a partially migrated target.
/// Both pools and transaction connections implement `Executor`, so the apply
/// path passes `&mut *tx` (same snapshot) while tests pass `&pool`.
pub async fn primary_key_columns<'e>(
    executor: impl Executor<'e, Database = sqlx::Postgres>,
    table: &str,
) -> Result<Vec<String>, ImportApplyError> {
    let cols: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname::text FROM pg_index i \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
         WHERE i.indrelid = to_regclass($1) AND i.indisprimary \
         ORDER BY array_position(i.indkey, a.attnum)",
    )
    .bind(table)
    .fetch_all(executor)
    .await?;
    for col in &cols {
        quote(col)?;
    }
    Ok(cols)
}

/// Destination-owned columns for `table`: values that only hold in the target
/// (see [`DESTINATION_OWNED_COLUMNS`]), never restored. A row trigger replaces
/// any supplied `guild_settings.cas_version` with the target's own sequence
/// value, and [`end_stay_proofs`] unsets `members.stay_proven` and
/// `gateway_sessions.verified_checkpoint`.
#[must_use]
pub fn destination_owned_columns(table: &str) -> Vec<&'static str> {
    DESTINATION_OWNED_COLUMNS
        .iter()
        .filter(|(owned_table, _)| *owned_table == table)
        .map(|(_, owned_column)| *owned_column)
        .collect()
}

/// Containment check restricted to the conflicting row: the `to_jsonb`
/// comparison runs on the single primary-keyed row instead of scanning the
/// whole table, so classifying N skipped rows costs N index lookups, not N
/// sequential scans. A missing incoming key compares NULL and never matches,
/// which conservatively reports divergent. Destination-owned columns are
/// excluded from both sides of the comparison, so a target-allocated token
/// (e.g. `guild_settings.cas_version`) never marks an identical re-run
/// divergent. Tables without a primary key fall back to the whole-table scan;
/// the only such exportable table is `member_erasure_audit`, so that path is
/// exceptional, never the common case.
#[must_use = "building the SQL performs no I/O"]
pub fn divergence_check_sql(
    table: &str,
    pk_columns: &[String],
) -> Result<String, ImportApplyError> {
    let table_q = quote(table)?;
    let owned = destination_owned_columns(table);
    let mut strip = String::new();
    for col in &owned {
        strip.push_str(&format!(" - '{col}'"));
    }
    if owned.is_empty() {
        if pk_columns.is_empty() {
            return Ok(format!(
                "SELECT EXISTS(SELECT 1 FROM {table_q} WHERE to_jsonb({table_q}.*) @> $1::jsonb)"
            ));
        }
        let mut keys = Vec::with_capacity(pk_columns.len());
        let mut pops = Vec::with_capacity(pk_columns.len());
        for col in pk_columns {
            let col_q = quote(col)?;
            keys.push(col_q.clone());
            pops.push(format!(
                "(jsonb_populate_record(NULL::{table_q}, $1)).{col_q}"
            ));
        }
        let (lhs, rhs) = if keys.len() == 1 {
            (keys.join(","), pops.join(","))
        } else {
            (
                format!("({})", keys.join(",")),
                format!("({})", pops.join(",")),
            )
        };
        return Ok(format!(
            "SELECT EXISTS(SELECT 1 FROM {table_q} WHERE {lhs} = {rhs} AND to_jsonb({table_q}.*) @> $1::jsonb)"
        ));
    }
    let stored = format!("(to_jsonb({table_q}.*){strip})");
    let incoming = format!("($1::jsonb{strip})");
    if pk_columns.is_empty() {
        return Ok(format!(
            "SELECT EXISTS(SELECT 1 FROM {table_q} WHERE {stored} @> {incoming})"
        ));
    }
    let mut keys = Vec::with_capacity(pk_columns.len());
    let mut pops = Vec::with_capacity(pk_columns.len());
    for col in pk_columns {
        let col_q = quote(col)?;
        keys.push(col_q.clone());
        pops.push(format!(
            "(jsonb_populate_record(NULL::{table_q}, $1)).{col_q}"
        ));
    }
    let (lhs, rhs) = if keys.len() == 1 {
        (keys.join(","), pops.join(","))
    } else {
        (
            format!("({})", keys.join(",")),
            format!("({})", pops.join(",")),
        )
    };
    Ok(format!(
        "SELECT EXISTS(SELECT 1 FROM {table_q} WHERE {lhs} = {rhs} AND {stored} @> {incoming})"
    ))
}

/// Insert for one validated row. Keyed tables use bare `ON CONFLICT DO
/// NOTHING` (any unique or exclusion conflict skips). Keyless tables have no
/// arbiter for `ON CONFLICT` to fire on, so they insert only when no
/// identical row exists; the 0-row result counts as skipped-identical.
/// Destination-owned columns are excluded from the identity comparison, so a
/// target-allocated token never forces a duplicate.
#[must_use = "building the SQL performs no I/O"]
pub fn insert_sql(table: &str, pk_columns: &[String]) -> Result<String, ImportApplyError> {
    let table_q = quote(table)?;
    if let Some((_, cutoff)) = ERASURE_FENCES.iter().find(|(name, _)| *name == table) {
        return Ok(format!(
            "INSERT INTO {table_q} SELECT * FROM jsonb_populate_record(NULL::{table_q}, $1)
             ON CONFLICT (guild_id, member_key) DO UPDATE SET {cutoff} = EXCLUDED.{cutoff}
             WHERE {table_q}.{cutoff} < EXCLUDED.{cutoff}"
        ));
    }
    if table == "privacy_opt_out_audit" {
        return Ok(INSERT_OPT_OUT_RECEIPT.to_owned());
    }
    if !pk_columns.is_empty() {
        return Ok(format!(
            "INSERT INTO {table_q} SELECT * FROM jsonb_populate_record(NULL::{table_q}, $1) ON CONFLICT DO NOTHING"
        ));
    }
    let owned = destination_owned_columns(table);
    let mut strip = String::new();
    for col in &owned {
        strip.push_str(&format!(" - '{col}'"));
    }
    let stored = format!("(to_jsonb({table_q}.*){strip})");
    let incoming = format!("(to_jsonb(_r){strip})");
    Ok(format!(
        "INSERT INTO {table_q} SELECT _r.* FROM jsonb_populate_record(NULL::{table_q}, $1) AS _r \
         WHERE NOT EXISTS (SELECT 1 FROM {table_q} WHERE {stored} = {incoming})"
    ))
}

/// Is this a late message that waits for its milestone? It names an `events` row
/// by its id, see [`WAITING_FOR_ROW`].
fn is_waiting_message(row: &ImportRow) -> bool {
    let family = row.row.get("family").and_then(serde_json::Value::as_str);
    row.table == "backfill_cursors" && family.is_some_and(|f| f.starts_with("late-message:"))
}

/// Insert a waiting message only if the target has the very row that it waits
/// for, and check that it is there. Both take the exported row. The time of the
/// last try may differ. Otherwise the message is reported as divergent.
fn waiting_message_sql() -> (String, String) {
    (
        format!(
            "INSERT INTO backfill_cursors
             SELECT note.* FROM jsonb_populate_record(NULL::backfill_cursors, $1::jsonb) AS note
             WHERE {WAITING_FOR_ROW} = $1::jsonb ->> 'waits_for_row' ON CONFLICT DO NOTHING"
        ),
        format!(
            "SELECT EXISTS (SELECT FROM backfill_cursors
             WHERE family = $1::jsonb ->> 'family' AND cursor = $1::jsonb ->> 'cursor'
               AND {WAITING_FOR_ROW} = $1::jsonb ->> 'waits_for_row')"
        ),
    )
}

/// Name the integrity violation when the server names one: a `Some` label for
/// constraint violations (named constraint, or class-23 SQLSTATE such as a
/// NOT NULL breach with no constraint name), `None` for every other server
/// error (timeout, undefined table, ...), which stays a redacted database
/// error instead of a misleading parent-row hint.
fn integrity_violation_label(code: Option<&str>, constraint: Option<&str>) -> Option<String> {
    if let Some(name) = constraint {
        return Some(name.to_owned());
    }
    if let Some(code) = code {
        if code.starts_with("23") {
            return Some(format!("SQLSTATE {code}"));
        }
    }
    None
}

/// Advance every sequence owned by one of `tables` past its column maximum,
/// without ever moving a sequence backwards. Discovered via `pg_depend`, so
/// tables with no owned sequence (natural keys) and tables absent from a
/// partially migrated target are no-ops.
async fn advance_owned_sequences(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tables: &[&str],
) -> Result<(), ImportApplyError> {
    for table in tables {
        let owned: Vec<(String, String)> = sqlx::query_as(
            "SELECT s.relname::text, a.attname::text \
             FROM pg_depend d \
             JOIN pg_class s ON s.oid = d.objid \
             JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
             WHERE d.refobjid = to_regclass($1) AND d.deptype = 'a' AND s.relkind = 'S'",
        )
        .bind(*table)
        .fetch_all(&mut **tx)
        .await?;
        for (sequence, column) in &owned {
            let table_q = quote(table)?;
            let seq_q = quote(sequence)?;
            let col_q = quote(column)?;
            // `setval` with `is_called = false` makes the next `nextval`
            // return exactly the set value (1 on an empty table, not 2).
            let sql = format!(
                "SELECT setval('{seq_q}'::regclass, GREATEST(COALESCE((SELECT MAX({col_q}) FROM {table_q}), 0) + 1, (SELECT last_value + CASE WHEN is_called THEN 1 ELSE 0 END FROM {seq_q})), false)"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(())
}

/// Bring stored milestones to their live values, and the member rows with them.
///
/// The gateway and the backfills move a milestone to an earlier message that they
/// learn of late, never to a later one. If the file has such a row and the target
/// has the older state of it, move it only if it is the same row, by id, key and
/// `recorded_at`, and only to an earlier time. So a row that was deleted and
/// written again is left alone and reported, and an older file cannot undo what
/// the target learned since.
///
/// `members` repeats three of these times. Set them from the events of this file
/// that the target now holds. This also completes a member whose row was in the
/// backup before the messages came, with no moved milestone at all.
async fn settle_milestones(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rows: &[ImportRow],
) -> Result<u64, sqlx::Error> {
    let milestones: serde_json::Value = rows
        .iter()
        .filter(|row| {
            let kind = row
                .row
                .get("event_type")
                .and_then(serde_json::Value::as_str);
            row.table == "events" && kind.is_some_and(|kind| MOVING_MILESTONES.contains(&kind))
        })
        .map(|row| row.row.clone())
        .collect();
    if milestones.as_array().is_none_or(Vec::is_empty) {
        return Ok(0);
    }
    let moved = sqlx::query(
        "UPDATE events AS stored
         SET occurred_at = live.occurred_at, source = live.source, metadata = live.metadata
         FROM jsonb_populate_recordset(NULL::events, $1) AS live
         WHERE stored.id = live.id AND stored.idempotency_key = live.idempotency_key
           AND stored.recorded_at = live.recorded_at AND live.occurred_at < stored.occurred_at",
    )
    .bind(&milestones)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE members AS member
         SET first_message_at = LEAST(member.first_message_at, held.first_message_at),
             third_message_at = LEAST(member.third_message_at, held.third_message_at),
             first_voice_at = LEAST(member.first_voice_at, held.first_voice_at)
         FROM (
             SELECT stored.guild_id, stored.member_id,
                 min(stored.occurred_at) FILTER (WHERE stored.event_type = 'first_message') AS first_message_at,
                 min(stored.occurred_at) FILTER (WHERE stored.event_type = 'third_message') AS third_message_at,
                 min(stored.occurred_at) FILTER (WHERE stored.event_type = 'first_voice_session') AS first_voice_at
             FROM events AS stored
             JOIN jsonb_populate_recordset(NULL::events, $1) AS live
               ON stored.id = live.id AND stored.idempotency_key = live.idempotency_key
             GROUP BY stored.guild_id, stored.member_id
         ) AS held
         WHERE member.guild_id = held.guild_id AND member.member_id = held.member_id
           AND (member.first_message_at, member.third_message_at, member.first_voice_at)
               IS DISTINCT FROM (LEAST(member.first_message_at, held.first_message_at),
                                 LEAST(member.third_message_at, held.third_message_at),
                                 LEAST(member.first_voice_at, held.first_voice_at))",
    )
    .bind(&milestones)
    .execute(&mut **tx)
    .await?;
    Ok(moved)
}

/// Take every table that the import can write or delete from, before it reads anything.
///
/// An opt-out, an erasure, a retention run or a bot that saves takes its tables in the same
/// order. So it waits for the whole import, or the import waits for it and sees what it did.
/// This also keeps the numbers of new rows still until `advance_owned_sequences` is done.
async fn lock_all(conn: &mut PgConnection, rows: &[ImportRow]) -> Result<(), sqlx::Error> {
    let there = tables(conn).await?;
    let has = |table: &&str| there.iter().any(|name| name == table);
    let removed = plan().tables;
    let removed = removed.iter().map(|entry| entry.table.as_str());
    let in_file = rows.iter().map(|row| row.table.as_str());
    let locked = removed.chain(in_file).chain(CHOICE_TABLES).filter(has);
    // A bot writes these two after the tables of its rows.
    let last = ["backfill_cursors", "gateway_sessions"];
    let last: Vec<&str> = last.into_iter().filter(has).collect();
    lock_tables(conn, locked, &last).await
}

/// Replay validated rows into the target inside one transaction. Each row is
/// mapped back onto its table's columns with `jsonb_populate_record`: keyed
/// tables insert with bare `ON CONFLICT DO NOTHING`, while the keyless
/// `member_erasure_audit` inserts only when no identical row exists, so an
/// identical re-run changes nothing either way. Rows apply in [`DUMP_TABLES`]
/// parent-first order. The transaction pins `TIME ZONE 'UTC'` (like the
/// exporter) so timestamptz comparison is session-independent.
/// Milestones and member times are settled next, see `settle_milestones`.
/// Returns inserted vs skipped counts plus the divergent subset: skipped rows
/// with no identical match (primary-keyed `target @> incoming` fails,
/// destination-owned columns excluded) keep
/// the target values and must be reconciled by hand. Afterwards the target has no
/// proof of any stay, see [`end_stay_proofs`]. A failed insert names
/// its table and constraint for integrity violations; other server errors
/// stay redacted database errors. An import that could delete what the bot has
/// stored in the target fails too, see `rollback_erasures`.
pub async fn apply_import(
    pool: &PgPool,
    rows: &[ImportRow],
) -> Result<ApplyOutcome, ImportApplyError> {
    if rows.iter().any(|row| {
        row.table == "scheduled_events_tombstone"
            && !is_canonical_tombstone_timestamp(row.row.get("deleted_at"))
    }) {
        return Err(ImportApplyError::InvalidTombstoneTimestamp);
    }
    let mut rows = [rows, &rows_of_notes(rows)].concat();
    let mut tx = pool.begin().await?;
    // The import must see what was stored while it waited for its tables.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL DateStyle TO 'ISO, YMD'")
        .execute(&mut *tx)
        .await?;
    lock_all(&mut tx, &rows).await?;
    let mut erasures = Erasures::compare(&mut tx, &rows).await?;
    erasures.redact(&mut rows);
    let rows = &rows;
    let ordered = ordered_rows(rows);
    let erased = erasures.repeat(&mut tx, rows).await?;
    let opted_in = erasures.let_back_in(&mut tx).await?;
    let mut inserted: u64 = 0;
    let mut skipped_rows: Vec<&ImportRow> = Vec::new();
    let mut divergent: u64 = 0;
    let mut per_table: Vec<TableOutcome> = Vec::new();
    let mut divergent_keys: Vec<String> = Vec::new();
    let mut divergence_sql_cache: BTreeMap<String, String> = BTreeMap::new();
    let mut insert_sql_cache: BTreeMap<String, String> = BTreeMap::new();
    let (waiting_insert_sql, waiting_check_sql) = waiting_message_sql();
    for row in &ordered {
        let waiting = is_waiting_message(row);
        if !waiting && !divergence_sql_cache.contains_key(row.table.as_str()) {
            let pk_cols = if row.table == "privacy_opt_out_audit" {
                OPT_OUT_RECEIPT_KEY.map(str::to_owned).to_vec()
            } else {
                primary_key_columns(&mut *tx, row.table.as_str()).await?
            };
            let divergence_sql = divergence_check_sql(row.table.as_str(), &pk_cols)?;
            let row_insert_sql = insert_sql(row.table.as_str(), &pk_cols)?;
            divergence_sql_cache.insert(row.table.clone(), divergence_sql);
            insert_sql_cache.insert(row.table.clone(), row_insert_sql);
        }
        let sql = if waiting {
            waiting_insert_sql.clone()
        } else {
            #[expect(
                clippy::expect_used,
                reason = "insert SQL for row.table was cached immediately above"
            )]
            insert_sql_cache
                .get(row.table.as_str())
                .expect("just cached")
                .clone()
        };
        let affected = match sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&row.row)
            .execute(&mut *tx)
            .await
        {
            Ok(done) => done.rows_affected(),
            Err(sqlx::Error::Database(db_err)) => {
                match integrity_violation_label(db_err.code().as_deref(), db_err.constraint()) {
                    Some(constraint) => {
                        let table_name = db_err.table().unwrap_or(row.table.as_str()).to_owned();
                        return Err(ImportApplyError::ConstraintViolation {
                            table: table_name,
                            constraint,
                        });
                    }
                    None => return Err(ImportApplyError::Database(sqlx::Error::Database(db_err))),
                }
            }
            Err(other) => return Err(ImportApplyError::Database(other)),
        };
        let entry = match per_table.iter_mut().find(|e| e.table == row.table) {
            Some(entry) => entry,
            None => {
                per_table.push(TableOutcome {
                    table: row.table.clone(),
                    inserted: 0,
                    skipped: 0,
                    left_out: 0,
                    divergent: 0,
                });
                #[expect(
                    clippy::expect_used,
                    reason = "per_table was just pushed immediately above"
                )]
                per_table.last_mut().expect("just pushed")
            }
        };
        if affected > 0 {
            inserted += affected;
            entry.inserted += affected;
        } else {
            entry.skipped += 1;
            skipped_rows.push(row);
        }
    }
    // What the target has removed since this file was made.
    let mut left_out: u64 = 0;
    for (table, rows) in erasures.take_back(&mut tx, rows).await? {
        let entry = per_table.iter_mut().find(|entry| entry.table == table);
        #[expect(
            clippy::expect_used,
            reason = "erasures.take_back only yields tables present in per_table"
        )]
        let entry = entry.expect("only rows of this import are taken back");
        entry.inserted -= rows;
        entry.left_out += rows;
        inserted -= rows;
        left_out += rows;
    }
    let kept_out = &erasures.kept_out;
    if !kept_out.is_empty() {
        divergent += kept_out.len() as u64;
        divergent_keys.push(format!(
            "privacy_opt_outs:{} members are still opted out here, but not in this file: {}",
            kept_out.len(),
            named(&kept_out[..kept_out.len().min(MAX_DIVERGENT_KEYS)])
        ));
    }
    let moved = settle_milestones(&mut tx, rows).await?;
    let mut skipped = skipped_rows.len() as u64;
    for row in &skipped_rows {
        let identical_sql = if is_waiting_message(row) {
            &waiting_check_sql
        } else {
            #[expect(
                clippy::expect_used,
                reason = "divergence SQL for row.table was cached during its insert loop"
            )]
            divergence_sql_cache
                .get(row.table.as_str())
                .expect("cached at its insert")
        };
        let mut incoming = row.row.clone();
        // The import may have given a receipt another id. An opt-out that was asked for
        // again has a later time in the file, and is the same one.
        let mut ignored = match row.table.as_str() {
            "privacy_opt_out_audit" => vec!["id"],
            "privacy_opt_outs" => vec!["opted_out_at"],
            // An erasure kept it, and each database cleared it at its own time. If it is open,
            // the restore has set it aside for staff, as it does with every open one.
            "moderation_scheduled_unbans" if row.row["reason"] == ERASED_UNBAN_REASON => {
                match row.row["state"].as_str() {
                    Some("staged" | "pending") => vec!["created_at", "state"],
                    _ => vec!["created_at"],
                }
            }
            _ => Vec::new(),
        };
        if receipt_row(&row.table).is_some() {
            ignored.extend(NOTES);
        }
        for column in ignored {
            incoming.as_object_mut().map(|row| row.remove(column));
        }
        let identical: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(identical_sql.clone()))
            .bind(&incoming)
            .fetch_one(&mut *tx)
            .await?;
        if !identical {
            let entry = per_table.iter_mut().find(|entry| entry.table == row.table);
            #[expect(
                clippy::expect_used,
                reason = "skipped rows come from tables already inserted into per_table"
            )]
            let entry = entry.expect("counted at its insert");
            if erasures.is_left_out(&mut tx, row).await? {
                skipped -= 1;
                left_out += 1;
                entry.skipped -= 1;
                entry.left_out += 1;
                continue;
            }
            divergent += 1;
            entry.divergent += 1;
            if divergent_keys.len() < MAX_DIVERGENT_KEYS {
                divergent_keys.push(format!("{}:{}", row.table, row_key_hint(&row.row)));
            }
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for row in &ordered {
        if !seen.contains(&row.table.as_str()) {
            seen.push(&row.table);
        }
    }
    advance_owned_sequences(&mut tx, &seen).await?;
    end_stay_proofs(&mut tx).await?;
    tx.commit().await?;
    Ok(ApplyOutcome {
        inserted,
        skipped,
        left_out,
        divergent,
        moved,
        erased,
        opted_in,
        per_table,
        divergent_keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(table: &str, row: &str) -> String {
        format!("{{\"table\":\"{table}\",\"row\":{row}}}")
    }

    #[test]
    fn valid_file_parses_in_order_with_blank_lines_skipped() {
        let contents = format!(
            "{}\n\n{}\n   \n{}\n",
            line(
                "member_levels",
                r#"{"guild_id":"g","member_id":"m2","xp":30}"#
            ),
            line("members", r#"{"guild_id":"g","member_id":"m"}"#),
            line(
                "member_levels",
                r#"{"guild_id":"g","member_id":"m3","xp":45}"#
            ),
        );
        let rows = parse_import(&contents).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].table, "member_levels");
        assert_eq!(rows[1].table, "members");
        assert_eq!(rows[2].table, "member_levels");
    }

    #[test]
    fn overlong_line_refuses_with_the_line_bound() {
        let overlong = format!(
            "{{\"table\":\"events\",\"row\":{{\"pad\":\"{}\"}}}}",
            "x".repeat(MAX_IMPORT_LINE_BYTES + 1)
        );
        let err = parse_import(&overlong).unwrap_err();
        assert!(matches!(err, ImportError::LineTooLong { .. }));
        let message = err.to_string();
        assert!(message.contains("exceeds"), "{message}");
        assert!(message.contains("line"), "{message}");
    }

    #[test]
    fn malformed_lines_name_the_physical_line() {
        let err =
            parse_import(&format!("{}\n{{broken\n", line("member_levels", "{}"))).unwrap_err();
        assert_eq!(err, ImportError::Malformed { line: 2 });
        assert!(err.to_string().contains("malformed import file"));
        assert!(err.to_string().contains("line 2"));

        let err = parse_import("{\"table\":\"member_levels\"}\n").unwrap_err();
        assert_eq!(err, ImportError::Malformed { line: 1 });

        let err = parse_import(&format!("{}\n", line("member_levels", "42"))).unwrap_err();
        assert_eq!(err, ImportError::Malformed { line: 1 });

        let err = parse_import("[1,2]\n").unwrap_err();
        assert_eq!(err, ImportError::Malformed { line: 1 });

        let err = parse_import("{\"table\":42,\"row\":{}}\n").unwrap_err();
        assert_eq!(err, ImportError::Malformed { line: 1 });
    }

    #[test]
    fn unknown_tables_refuse_with_the_table_name() {
        let err = parse_import(&format!("{}\n", line("no_such_table", "{}"))).unwrap_err();
        assert_eq!(
            err,
            ImportError::UnknownTable {
                table: "no_such_table".to_owned()
            }
        );
        assert!(err.to_string().contains("unknown table"));
        assert!(err.to_string().contains("no_such_table"));

        let err = parse_import(&format!("{}\n", line("rank_ladder", "{}"))).unwrap_err();
        assert_eq!(
            err,
            ImportError::UnknownTable {
                table: "rank_ladder".to_owned()
            }
        );
    }

    #[test]
    fn quote_rejects_non_static_names() {
        assert!(quote("members").is_ok());
        assert!(quote("members; DROP TABLE x").is_err());
        assert!(quote("").is_err());
    }

    #[test]
    fn ordered_rows_replays_parents_before_children_stably() {
        let rows = parse_import(&format!(
            "{}\n{}\n{}\n{}\n",
            line("ticket_transcripts", "{}"),
            line("tickets", "{\"k\":\"b\"}"),
            line("tickets", "{\"k\":\"a\"}"),
            line("members", "{}"),
        ))
        .unwrap();
        let tables: Vec<&str> = ordered_rows(&rows)
            .iter()
            .map(|row| row.table.as_str())
            .collect();
        assert_eq!(
            tables,
            vec!["members", "tickets", "tickets", "ticket_transcripts"]
        );
        let ordered = ordered_rows(&rows);
        assert_eq!(
            ordered[1].row,
            serde_json::json!({"k": "b"}),
            "first tickets row keeps file order"
        );

        let rows = parse_import(&format!(
            "{}\n{}\n{}\n",
            line("voice_room_blocks", "{}"),
            line("voice_join_grants", "{}"),
            line("voice_rooms", "{}"),
        ))
        .unwrap();
        let tables: Vec<&str> = ordered_rows(&rows)
            .iter()
            .map(|row| row.table.as_str())
            .collect();
        assert_eq!(
            tables,
            vec!["voice_rooms", "voice_room_blocks", "voice_join_grants"]
        );
    }

    #[test]
    fn row_key_hint_truncation_never_panics_on_multibyte_rows() {
        let wide = "é".repeat(200);
        let hint = row_key_hint(&serde_json::json!({"note": wide}));
        assert!(hint.chars().count() <= 80, "hint is bounded");
    }

    #[test]
    fn divergence_check_sql_is_keyed_by_primary_key() {
        let single =
            divergence_check_sql("xp_awards", &["id".to_owned()]).expect("valid keyed sql");
        assert!(
            single.contains("\"id\" = (jsonb_populate_record(NULL::\"xp_awards\", $1)).\"id\""),
            "single-column key restricts the row: {single}"
        );
        assert!(single.contains("@> $1::jsonb"), "still a containment check");
        assert!(
            !single.contains("SELECT 1 FROM \"xp_awards\" WHERE to_jsonb("),
            "no bare scan"
        );

        let composite = divergence_check_sql(
            "member_levels",
            &["guild_id".to_owned(), "member_id".to_owned()],
        )
        .expect("valid composite sql");
        assert!(
            composite.contains("(\"guild_id\",\"member_id\") = ("),
            "composite key compares as a row: {composite}"
        );
        assert!(
            composite.contains("(jsonb_populate_record(NULL::\"member_levels\", $1)).\"guild_id\""),
            "incoming values come from the import document: {composite}"
        );

        let fallback = divergence_check_sql("member_levels", &[]).expect("fallback sql");
        assert!(
            fallback.contains("WHERE to_jsonb("),
            "keyless tables keep the whole-table check: {fallback}"
        );

        assert!(divergence_check_sql("Members", &["id".to_owned()]).is_err());
        assert!(divergence_check_sql("member_levels", &["Member_Id".to_owned()]).is_err());
    }
}
