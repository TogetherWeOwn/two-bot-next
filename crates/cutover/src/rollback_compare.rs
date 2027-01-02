//! `rollback-delta compare`: does a restored database hold every row of the frozen
//! source, in its latest state?
//!
//! The export finds a change by its time and the import reports only rows that the
//! export held. Neither sees a deleted row, or a change that left the time alone. This
//! compares tables (columns, primary key, triggers, constraints, and indexes),
//! sequences, and rows themselves. The tables and sequences come from the catalogs
//! of both databases, not from a list: a table that nobody classified is compared like
//! every other one.
//!
//! The source is the only truth, so a row has to be as it is there. `RULES` holds the one
//! difference that has to be: the import ends every proof of a stay, and no gateway has
//! run yet. Whatever else a restore changes is named. A gap in `RULES` keeps the bot off.
//! It can never hide a row.
//!
//! Both databases are only read, each in one snapshot. Rows are compared by a digest of
//! every column as PostgreSQL writes it, and only keys are printed.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use thiserror::Error;

use crate::legacy_verify::{read_only_transaction, VerifyError};

/// What has to differ in one table. Every other table has to be equal.
struct Rule {
    table: &'static str,
    /// A column with the SQL for the value that the import gives the source row.
    becomes: Option<(&'static str, &'static str)>,
    /// Has to be true of every restored row, also of one that is equal.
    holds: &'static str,
    /// The restored database must have no row, whatever the source has.
    empty: bool,
}

const EQUAL: Rule = Rule {
    table: "",
    becomes: None,
    holds: "TRUE",
    empty: false,
};

/// What `end_stay_proofs` leaves of a payload. If the two ever differ, the row is named.
const WITHOUT_QUEUED_PROOF: &str = r#"regexp_replace(payload, ',"proven_join_ms":[0-9]+', '')"#;

/// True of a payload without a proof, however JSON writes it. A payload can be cut off, so
/// this reads text. Quotes in a value are escaped, so only a name has a colon after its
/// closing quote. The second part is a name with a letter written as an escape. No version
/// writes one, and it could be the name of the proof.
const NO_QUEUED_PROOF: &str = r#"payload IS NULL OR payload !~
    '"proven_join_ms"\s*:|"([^"\\]|\\.)*\\u00[4-7]([^"\\]|\\.)*"\s*:'"#;

const RULES: &[Rule] = &[
    // The proofs must be gone, whatever the source says. See `end_stay_proofs`.
    Rule {
        table: "members",
        becomes: Some(("stay_proven", "NULL")),
        ..EQUAL
    },
    Rule {
        table: "gateway_sessions",
        becomes: Some(("verified_checkpoint", "NULL")),
        ..EQUAL
    },
    Rule {
        table: "gateway_onboarding_jobs",
        becomes: Some(("payload", WITHOUT_QUEUED_PROOF)),
        holds: NO_QUEUED_PROOF,
        ..EQUAL
    },
    // From #3770. A row there says that the gateway already ran on this database.
    Rule {
        table: "gateway_starts",
        empty: true,
        ..EQUAL
    },
];

#[derive(Debug, Error)]
pub enum CompareError {
    #[error("both URLs name the same database, or this command already runs")]
    SameDatabase,
    #[error("the source has no events table, so it is not the database of the bot")]
    NoSource,
    #[error("cannot read {0} (details omitted)")]
    Read(String),
    #[error("database error (details omitted)")]
    Database(#[from] sqlx::Error),
    #[error("cannot write the result")]
    Output(#[from] std::io::Error),
}

impl From<VerifyError> for CompareError {
    fn from(error: VerifyError) -> Self {
        match error {
            VerifyError::Database(inner) => Self::Database(inner),
            other => Self::Read(other.to_string()),
        }
    }
}

#[derive(Debug, Default)]
pub struct Comparison {
    pub tables: usize,
    pub sequences: usize,
    /// Rows of the source.
    pub rows: u64,
    /// Zero is the only value with which the bot may start.
    pub differences: u64,
}

struct Relation {
    /// The key columns by name. Empty without a primary key.
    key: Vec<String>,
    names: Vec<String>,
    /// Every column with its type, in an order that both databases share.
    columns: String,
    /// Non-internal triggers with enabled state and definition.
    triggers: Vec<String>,
    /// Table constraints (foreign keys, checks, unique, primary keys) with validation state.
    constraints: Vec<String>,
    /// Table indexes with validity/readiness flags and definition.
    indexes: Vec<String>,
}

#[derive(Default)]
struct Catalog {
    tables: BTreeMap<String, Relation>,
    sequences: BTreeSet<String>,
}

async fn begin<'c>(
    connection: &'c mut sqlx::PgConnection,
) -> Result<Transaction<'c, Postgres>, CompareError> {
    let mut tx = read_only_transaction(connection).await?;
    for setting in [
        // A large table takes longer than the usual limit.
        "SET LOCAL statement_timeout TO 0",
        // Fail instead of leaving out rows that a policy hides.
        "SET LOCAL row_security TO off",
        // Otherwise a server's or login's own setting makes equal rows or definitions differ.
        "SET LOCAL search_path TO pg_catalog, public",
        "SET LOCAL extra_float_digits TO 1",
        "SET LOCAL IntervalStyle TO 'postgres'",
    ] {
        sqlx::query(setting).execute(&mut *tx).await?;
    }
    Ok(tx)
}

/// Name, whether it is a sequence, then the fields of [`Relation`].
#[derive(sqlx::FromRow)]
struct RelationRow {
    name: String,
    is_sequence: bool,
    key: Vec<String>,
    names: Vec<String>,
    columns: String,
    triggers: Vec<String>,
    constraints: Vec<String>,
    indexes: Vec<String>,
}

async fn catalog(tx: &mut Transaction<'_, Postgres>) -> Result<Catalog, CompareError> {
    let relations: Vec<RelationRow> = sqlx::query_as(
        "SELECT c.relname::text AS name,
                c.relkind = 'S' AS is_sequence,
                ARRAY(SELECT a.attname::text
                      FROM pg_index i
                      CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(attnum, place)
                      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
                      WHERE i.indrelid = c.oid AND i.indisprimary ORDER BY k.place) AS key,
                ARRAY(SELECT a.attname::text FROM pg_attribute a
                      WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                      ORDER BY a.attname::text COLLATE \"C\") AS names,
                COALESCE((SELECT string_agg(format('%I %s', a.attname,
                                     format_type(a.atttypid, a.atttypmod)), ', '
                                     ORDER BY a.attname::text COLLATE \"C\")
                          FROM pg_attribute a
                          WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), '')
                    AS columns,
                ARRAY(SELECT format('%s %s', t.tgenabled, pg_get_triggerdef(t.oid))
                      FROM pg_trigger t
                      WHERE t.tgrelid = c.oid AND NOT t.tgisinternal
                      ORDER BY t.tgname::text COLLATE \"C\") AS triggers,
                ARRAY(SELECT format('%s %s %s', con.conname, con.convalidated,
                                    pg_get_constraintdef(con.oid))
                      FROM pg_constraint con
                      WHERE con.conrelid = c.oid
                      ORDER BY con.conname::text COLLATE \"C\") AS constraints,
                ARRAY(SELECT format('%s %s %s %s', ic.relname, i.indisvalid, i.indisready,
                                    pg_get_indexdef(i.indexrelid))
                      FROM pg_index i
                      JOIN pg_class ic ON ic.oid = i.indexrelid
                      WHERE i.indrelid = c.oid
                      ORDER BY ic.relname::text COLLATE \"C\") AS indexes
         FROM pg_class c
         WHERE c.relnamespace = 'public'::regnamespace
           AND c.relkind IN ('r', 'p', 'f', 'S') AND NOT c.relispartition",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut catalog = Catalog::default();
    for row in relations {
        if row.is_sequence {
            catalog.sequences.insert(row.name);
        } else {
            let relation = Relation {
                key: row.key,
                names: row.names,
                columns: row.columns,
                triggers: row.triggers,
                constraints: row.constraints,
                indexes: row.indexes,
            };
            catalog.tables.insert(row.name, relation);
        }
    }
    Ok(catalog)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Relation {
    /// What identifies a row. Without a primary key that is every column.
    fn row_key(&self) -> &[String] {
        if self.key.is_empty() {
            &self.names
        } else {
            &self.key
        }
    }
}

/// Each value as PostgreSQL writes it, so the guide's lookup finds it again.
fn key_sql(key: &[String]) -> String {
    let columns: Vec<String> = key
        .iter()
        .map(|c| format!("t.{}::text", quoted(c)))
        .collect();
    format!("jsonb_build_array({})::text", columns.join(", "))
}

#[derive(sqlx::FromRow)]
struct Row {
    row_key: String,
    digest: Vec<u8>,
    holds: bool,
}

/// One row per table row in key order, the same order on every server. In a table without
/// a primary key a changed row is one missing and one extra.
///
/// A digest covers the whole row as text, column by column. PostgreSQL writes NULL there
/// as nothing and every value as something, so no two different rows look the same.
fn rows_sql(table: &str, relation: &Relation, rule: &Rule, after_import: bool) -> String {
    let columns: Vec<String> = relation
        .names
        .iter()
        .map(|name| match rule.becomes {
            Some((column, value)) if after_import && column == name => value.to_owned(),
            _ => format!("t.{}", quoted(name)),
        })
        .collect();
    format!(
        "SELECT * FROM (SELECT {} AS row_key,
                               sha256(convert_to(ROW({})::text, 'UTF8')) AS digest,
                               {} AS holds
                        FROM public.{} t) rows
         ORDER BY row_key COLLATE \"C\"",
        key_sql(relation.row_key()),
        columns.join(", "),
        rule.holds,
        quoted(table)
    )
}

/// The key as `column=value`. IDs, numbers and dates are shown. Anything else, such as
/// a name that somebody chose or a token, is shown as the start of its SHA-256.
fn shown_key(columns: &[String], key: &str) -> String {
    let values: Vec<Option<String>> = serde_json::from_str(key).unwrap_or_default();
    let shown = |(column, value): (&String, &Option<String>)| match value {
        None => format!("{column} is null"),
        Some(text)
            if column != "id"
                && !column.ends_with("_id")
                && !matches!(text.as_str(), "true" | "false")
                && !text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"-:.+TZ ".contains(&b)) =>
        {
            let digest = Sha256::digest(text.as_bytes());
            let start: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            format!("{column}=sha256:{start}")
        }
        // Debug escapes a line break, so a key can never look like another line.
        Some(text) => format!("{column}={}", format!("{text:?}").trim_matches('"')),
    };
    let parts: Vec<String> = columns.iter().zip(&values).map(shown).collect();
    parts.join(" ")
}

/// The last value of a sequence, the next one counted in the direction in which it runs,
/// and how it is set up.
async fn sequence_position(
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
) -> Result<(i64, i64, String), sqlx::Error> {
    let relation = format!("public.{}", quoted(name));
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT last_value, (last_value + CASE WHEN is_called THEN s.seqincrement ELSE 0 END)
                            * sign(s.seqincrement)::bigint,
                format('%s %s %s %s', s.seqincrement, s.seqmin, s.seqmax, s.seqcycle)
         FROM {relation}, pg_sequence s WHERE s.seqrelid = $1::regclass"
    )))
    .bind(&relation)
    .fetch_one(&mut **tx)
    .await
}

/// Compare every table and sequence in `public`. `write` gets one line for each
/// difference.
pub async fn compare(
    source: &PgPool,
    restored: &PgPool,
    write: &mut dyn FnMut(String) -> std::io::Result<()>,
) -> Result<Comparison, CompareError> {
    let (mut source, mut restored) = (source.acquire().await?, restored.acquire().await?);
    let (mut source, mut restored) = (begin(&mut source).await?, begin(&mut restored).await?);
    // Locks count per database, so the second one fails if both are the same.
    for tx in [&mut source, &mut restored] {
        let locked: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtextextended('rollback:compare', 0))",
        )
        .fetch_one(&mut **tx)
        .await?;
        if !locked {
            return Err(CompareError::SameDatabase);
        }
    }
    let (here, there) = (catalog(&mut source).await?, catalog(&mut restored).await?);
    if !here.tables.contains_key("events") {
        return Err(CompareError::NoSource);
    }
    let mut result = Comparison::default();

    let tables: BTreeSet<&String> = here.tables.keys().chain(there.tables.keys()).collect();
    for table in tables {
        result.tables += 1;
        let problem = match (here.tables.get(table), there.tables.get(table)) {
            (Some(a), Some(b)) if a.columns == b.columns && a.key == b.key => {
                for (same, schema_problem) in [
                    (a.triggers == b.triggers, "other triggers on"),
                    (a.constraints == b.constraints, "other constraints on"),
                    (a.indexes == b.indexes, "other indexes on"),
                ] {
                    if !same {
                        result.differences += 1;
                        write(format!("{schema_problem} table {table}"))?;
                    }
                }
                let rule = RULES
                    .iter()
                    .find(|rule| rule.table == table)
                    .unwrap_or(&EQUAL);
                compare_table(
                    &mut source,
                    &mut restored,
                    (table.as_str(), a),
                    rule,
                    &mut result,
                    write,
                )
                .await?;
                continue;
            }
            (Some(_), Some(_)) => "other columns or another key in",
            (Some(_), None) => "missing",
            _ => "extra",
        };
        result.differences += 1;
        write(format!("{problem} table {table}"))?;
    }

    for name in here.sequences.union(&there.sequences) {
        result.sequences += 1;
        let read = |_| CompareError::Read(name.clone());
        let line = if !there.sequences.contains(name) {
            format!("missing sequence {name}")
        } else if !here.sequences.contains(name) {
            format!("extra sequence {name}")
        } else {
            let (last, next, setup) = sequence_position(&mut source, name).await.map_err(read)?;
            let (_, restored_next, restored_setup) =
                sequence_position(&mut restored, name).await.map_err(read)?;
            if setup != restored_setup {
                format!("other settings of sequence {name}")
            } else if restored_next < next {
                format!("behind sequence {name}: the source is at {last}")
            } else {
                continue;
            }
        };
        result.differences += 1;
        write(line)?;
    }
    source.rollback().await?;
    restored.rollback().await?;
    Ok(result)
}

async fn compare_table(
    source: &mut Transaction<'_, Postgres>,
    restored: &mut Transaction<'_, Postgres>,
    (table, relation): (&str, &Relation),
    rule: &Rule,
    result: &mut Comparison,
    write: &mut dyn FnMut(String) -> std::io::Result<()>,
) -> Result<(), CompareError> {
    let read = |_| CompareError::Read(table.to_owned());
    let ours = rows_sql(table, relation, rule, true);
    let theirs = rows_sql(table, relation, rule, false);
    let mut ours = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(ours)).fetch(&mut **source);
    let mut theirs = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(theirs)).fetch(&mut **restored);
    let mut a = ours.try_next().await.map_err(read)?;
    let mut b = theirs.try_next().await.map_err(read)?;
    loop {
        let order = match (&a, &b) {
            (None, None) => return Ok(()),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(x), Some(y)) => x.row_key.cmp(&y.row_key),
        };
        let difference = match (&a, &b) {
            (Some(x), _) if order.is_lt() => (!rule.empty).then_some(("missing", x)),
            (_, Some(y)) if order.is_gt() => Some(("extra", y)),
            (Some(x), Some(y)) => {
                let same = x.digest == y.digest && y.holds && !rule.empty;
                (!same).then_some(("different", x))
            }
            _ => None,
        };
        if let Some((kind, row)) = difference {
            result.differences += 1;
            let key = shown_key(relation.row_key(), &row.row_key);
            write(format!("{kind} {table} {key}"))?;
        }
        if order.is_le() {
            result.rows += 1;
            a = ours.try_next().await.map_err(read)?;
        }
        if order.is_ge() {
            b = theirs.try_next().await.map_err(read)?;
        }
    }
}

impl Comparison {
    /// The totals, without any key.
    #[must_use]
    pub fn summary(&self) -> [String; 2] {
        let result = if self.differences == 0 {
            "EQUAL: no row went back to an earlier state".to_owned()
        } else {
            format!(
                "NOT EQUAL: {} differences. Keep the bot off",
                self.differences
            )
        };
        [
            format!(
                "compared {} tables with {} rows, and {} sequences",
                self.tables, self.rows, self.sequences
            ),
            result,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_core::backup::dump_file::is_destination_owned;

    #[test]
    fn keys_show_ids_and_dates_but_no_words() {
        let columns = ["guild_id", "name", "day", "place", "on", "by"].map(str::to_owned);
        let key = r#"["1773", "secret\nword", "2026-12-28", "4", "true", null]"#;
        let shown = shown_key(&columns, key);
        let (start, rest) = shown.split_once(" name=sha256:").unwrap();
        assert_eq!(start, "guild_id=1773");
        assert_eq!(&rest[16..], " day=2026-12-28 place=4 on=true by is null");
        assert!(!shown.contains("secret") && !shown.contains('\n'));
        let line = shown_key(&["id".to_owned()], r#"["a\nmissing table x"]"#);
        assert!(!line.contains('\n'), "{line}");
    }

    /// A proof column that no rule names would keep the bot off for good.
    #[test]
    fn every_rule_stands_for_a_proof_that_the_import_ends() {
        for rule in RULES {
            let Some((column, _)) = rule.becomes else {
                continue;
            };
            let owned = is_destination_owned(rule.table, column);
            assert!(owned || rule.table == "gateway_onboarding_jobs", "{column}");
        }
    }
}
