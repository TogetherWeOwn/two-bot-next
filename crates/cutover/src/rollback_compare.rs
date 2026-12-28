//! `rollback-delta compare`: does a restored database hold every row of the frozen
//! source, in its latest state?
//!
//! The export finds a change by its time and the import reports only rows that the
//! export held. Neither sees a deleted row, or a change that left the time alone. So
//! this looks at the rows themselves. The tables and sequences come from the catalogs
//! of both databases, not from a list: a table that nobody classified is compared like
//! every other one. The only list here is `RULES`, what may differ and why. A gap in
//! it keeps the bot off. It can never hide a row.
//!
//! A rule stands for something that a restore or the recovery after it does, and it
//! accepts no more than that code does. Whatever the operator can settle has no rule.
//!
//! Both databases are only read, each in one snapshot. Rows are compared by a digest of
//! every column as PostgreSQL writes it, and only keys are printed.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use futures_util::TryStreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use thiserror::Error;

use two_bot_core::backup::dump::{PAYLOAD_WITHOUT_PROOF, UNBAN_IS_OPEN, UNBAN_MAY_HAVE_RUN};

use crate::legacy_verify::{read_only_transaction, VerifyError};

/// What may differ in one table. Everything else has to be equal. Each condition is that
/// of the code which makes the difference, and shares its SQL where it has any.
struct Rule {
    table: &'static str,
    /// Columns with the SQL for the value that a restore gives the source row.
    becomes: &'static [(&'static str, &'static str)],
    /// Column, value and condition. The unchanged row is accepted too, and one that
    /// changed like this counts as explained.
    may_become: &'static [(&'static str, &'static str, &'static str)],
    /// Columns that are not compared as they are.
    apart: &'static [&'static str],
    /// A number made of the columns in `apart`. It may be higher in the restored
    /// database, but never lower.
    rises: Option<&'static str>,
    /// When the row was written, and what else is true of one that the recovery writes.
    /// Only such a row may be extra or have risen.
    recovery: Option<(&'static str, &'static str)>,
    /// All rows may be missing, as after a restore, but not some of them.
    cleared: bool,
    /// Has to be true of every restored row, also of one that is equal.
    holds: &'static str,
    reason: &'static str,
}

const EQUAL: Rule = Rule {
    table: "",
    becomes: &[],
    may_become: &[],
    apart: &[],
    rises: None,
    recovery: None,
    cleared: false,
    holds: "TRUE",
    reason: "",
};

const CLEARED: Rule = Rule {
    cleared: true,
    reason: "a restore clears this table, and the bot does not need its rows back",
    ..EQUAL
};

const RULES: &[Rule] = &[
    // The proofs must be gone, whatever the source says. See `end_stay_proofs`.
    Rule {
        table: "members",
        becomes: &[("stay_proven", "NULL")],
        ..EQUAL
    },
    Rule {
        table: "gateway_sessions",
        becomes: &[("verified_checkpoint", "NULL")],
        ..EQUAL
    },
    Rule {
        table: "gateway_onboarding_jobs",
        becomes: &[("payload", PAYLOAD_WITHOUT_PROOF)],
        // The second part is a letter of the name written as a JSON escape.
        holds: r#"payload IS NULL OR payload !~ '"proven_join_ms"|\\u00[4-7]'"#,
        ..EQUAL
    },
    // From #3770. A row there says that the gateway already ran on this database.
    Rule {
        table: "gateway_starts",
        cleared: true,
        holds: "FALSE",
        reason: "a restore clears this mark, and the bot sets it again when it starts",
        ..EQUAL
    },
    // A trigger gives a new token on every write, and tokens count down. A lower one was
    // never given out for the row in the source, so no old token fits it.
    Rule {
        table: "guild_settings",
        apart: &["cas_version"],
        rises: Some("-cas_version"),
        reason: "the restored database gave new tokens for these settings",
        ..EQUAL
    },
    // When a migration ran. Which ones ran, and their checksums, has to be equal.
    Rule {
        table: "_sqlx_migrations",
        apart: &["installed_on", "execution_time"],
        ..EQUAL
    },
    Rule {
        table: "_two_bot_migrations",
        apart: &["installed_on", "execution_time"],
        ..EQUAL
    },
    // An unban that the source has finished is not open, so it is named: it would run twice.
    Rule {
        table: "moderation_scheduled_unbans",
        may_become: &[
            ("state", "'quarantined'", UNBAN_IS_OPEN),
            ("dispatch_uncertain", "TRUE", UNBAN_MAY_HAVE_RUN),
        ],
        reason: "the restore quarantined these open unbans, so they cannot run. Settle them with docs/moderation-disable-preflight.md",
        ..EQUAL
    },
    Rule {
        table: "steam_member_erasure_fences",
        apart: &["erased_at"],
        rises: Some("(extract(epoch FROM erased_at) * 1000000)::bigint"),
        recovery: Some(("erased_at", "TRUE")),
        reason: "cutoffs of the erasures that the recovery repeated",
        ..EQUAL
    },
    Rule {
        table: "music_member_erasure_fences",
        apart: &["fenced_at"],
        rises: Some("(extract(epoch FROM fenced_at) * 1000000)::bigint"),
        recovery: Some(("fenced_at", "TRUE")),
        reason: "cutoffs of the erasures that the recovery repeated",
        ..EQUAL
    },
    Rule {
        table: "privacy_opt_out_audit",
        recovery: Some(("opted_out_at", "starts_with(actor, 'restore:')")),
        reason: "receipts of the opt-outs that repeat-privacy repeated",
        ..EQUAL
    },
    Rule {
        table: "member_erasure_audit",
        recovery: Some(("erased_at", "TRUE")),
        reason: "receipts of the erasures that the recovery repeated",
        ..EQUAL
    },
    Rule {
        table: "steam_member_games",
        ..CLEARED
    },
    Rule {
        table: "steam_member_links",
        ..CLEARED
    },
    Rule {
        table: "music_play_history",
        ..CLEARED
    },
    Rule {
        table: "voice_heat_hours",
        ..CLEARED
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Only the source has it.
    Missing,
    /// Only the restored database has it.
    Extra,
    Different,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Extra => "extra",
            Self::Different => "different",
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
    pub unexplained: u64,
    /// By table and kind: how many, and why that is no loss.
    pub explained: BTreeMap<(String, Kind), (u64, &'static str)>,
}

struct Relation {
    /// The key columns by name. Empty without a primary key.
    key: Vec<String>,
    names: Vec<String>,
    /// Every column with its type, in an order that both databases share.
    columns: String,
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
        // Otherwise a server's or login's own setting makes equal rows look different.
        "SET LOCAL extra_float_digits TO 1",
        "SET LOCAL IntervalStyle TO 'postgres'",
    ] {
        sqlx::query(setting).execute(&mut *tx).await?;
    }
    Ok(tx)
}

/// Name, whether it is a sequence, then the fields of [`Relation`].
type RelationRow = (String, bool, Vec<String>, Vec<String>, String);

async fn catalog(tx: &mut Transaction<'_, Postgres>) -> Result<Catalog, CompareError> {
    let relations: Vec<RelationRow> = sqlx::query_as(
        "SELECT c.relname::text, c.relkind = 'S',
                ARRAY(SELECT a.attname::text
                      FROM pg_index i
                      CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(attnum, place)
                      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
                      WHERE i.indrelid = c.oid AND i.indisprimary ORDER BY k.place),
                ARRAY(SELECT a.attname::text FROM pg_attribute a
                      WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                      ORDER BY a.attname::text COLLATE \"C\"),
                COALESCE((SELECT string_agg(format('%I %s', a.attname,
                                     format_type(a.atttypid, a.atttypmod)), ', '
                                     ORDER BY a.attname::text COLLATE \"C\")
                          FROM pg_attribute a
                          WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), '')
         FROM pg_class c
         WHERE c.relnamespace = 'public'::regnamespace
           AND c.relkind IN ('r', 'p', 'f', 'S') AND NOT c.relispartition",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut catalog = Catalog::default();
    for (name, is_sequence, key, names, columns) in relations {
        if is_sequence {
            catalog.sequences.insert(name);
        } else {
            let relation = Relation {
                key,
                names,
                columns,
            };
            catalog.tables.insert(name, relation);
        }
    }
    Ok(catalog)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn key_sql(key: &[String]) -> String {
    let columns: Vec<String> = key.iter().map(|c| format!("t.{}", quoted(c))).collect();
    format!("jsonb_build_array({})::text", columns.join(", "))
}

/// The latest write that the source shows, in microseconds. What the recovery wrote into
/// the restored database is later. A row that came with the backup is not.
async fn last_write(source: &mut Transaction<'_, Postgres>) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (extract(epoch FROM GREATEST(
             (SELECT max(occurred_at) FROM public.events),
             (SELECT max(updated_at) FROM public.gateway_sessions),
             (SELECT max(opted_out_at) FROM public.privacy_opt_out_audit),
             (SELECT max(erased_at) FROM public.member_erasure_audit))) * 1000000)::bigint",
    )
    .fetch_one(&mut **source)
    .await
}

#[derive(sqlx::FromRow)]
struct Row {
    row_key: String,
    digest: Vec<u8>,
    /// Of the row as `Rule::may_become` changes it.
    changed: Option<Vec<u8>>,
    /// `Rule::rises`.
    height: Option<i64>,
    /// Whether the recovery wrote it, by `Rule::recovery`.
    recovered: bool,
    holds: bool,
}

/// One row per table row in key order, the same order on every server. A table without
/// a primary key goes by the digest, so a changed row is one missing and one extra.
///
/// A digest covers the whole row as text, column by column. PostgreSQL writes NULL there
/// as nothing and every value as something, so no two different rows look the same.
fn rows_sql(
    table: &str,
    relation: &Relation,
    rule: &Rule,
    after_restore: bool,
    last_write: Option<i64>,
) -> String {
    let digest = |change: &dyn Fn(&str) -> Option<String>| {
        let columns: Vec<String> = relation
            .names
            .iter()
            .filter(|name| !rule.apart.contains(&name.as_str()))
            .map(|name| change(name).unwrap_or_else(|| format!("t.{}", quoted(name))))
            .collect();
        format!(
            "sha256(convert_to(ROW({})::text, 'UTF8'))",
            columns.join(", ")
        )
    };
    let becomes = |name: &str| {
        let (_, value) = rule.becomes.iter().find(|(column, _)| *column == name)?;
        after_restore.then(|| (*value).to_owned())
    };
    let may_become = |name: &str| {
        let (column, value, when) = rule.may_become.iter().find(|entry| entry.0 == name)?;
        Some(format!("CASE WHEN {when} THEN {value} ELSE {column} END"))
    };
    let row = digest(&becomes);
    let changed = if rule.may_become.is_empty() {
        "NULL::bytea".to_owned()
    } else {
        digest(&may_become)
    };
    let key = if relation.key.is_empty() {
        format!("encode({row}, 'hex')")
    } else {
        key_sql(&relation.key)
    };
    let recovered = match (rule.recovery, last_write) {
        (Some((at, and)), Some(last)) => format!(
            "COALESCE({at} <= now() AND extract(epoch FROM {at}) * 1000000 > {last} AND {and}, FALSE)"
        ),
        _ => "FALSE".to_owned(),
    };
    format!(
        "SELECT * FROM (SELECT {key} AS row_key, {row} AS digest, {changed} AS changed,
                               {} AS height, {recovered} AS recovered, {} AS holds
                        FROM public.{} t) rows
         ORDER BY row_key COLLATE \"C\"",
        rule.rises.unwrap_or("NULL::bigint"),
        rule.holds,
        quoted(table)
    )
}

/// The key as `column=value`. IDs, numbers and dates are shown. Anything else, such as
/// a name that somebody chose or a token, is shown as the start of its SHA-256.
fn shown_key(columns: &[String], key: &str) -> String {
    let Ok(Value::Array(values)) = serde_json::from_str(key) else {
        return format!("row={}", key.get(..16).unwrap_or(key));
    };
    let shown = |(column, value): (&String, &Value)| match value {
        Value::String(text)
            if column != "id"
                && !column.ends_with("_id")
                && !text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"-:.+TZ ".contains(&b)) =>
        {
            let digest = Sha256::digest(text.as_bytes());
            let start: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            format!("{column}=sha256:{start}")
        }
        // Debug escapes a line break, so a key can never look like another line.
        Value::String(text) => format!("{column}={}", format!("{text:?}").trim_matches('"')),
        other => format!("{column}={other}"),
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
/// difference that no rule explains.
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
    let last_write = last_write(&mut source).await?;
    let mut result = Comparison::default();

    let tables: BTreeSet<&String> = here.tables.keys().chain(there.tables.keys()).collect();
    for table in tables {
        result.tables += 1;
        let problem = match (here.tables.get(table), there.tables.get(table)) {
            (Some(a), Some(b)) if a.columns == b.columns && a.key == b.key => {
                let rule = RULES
                    .iter()
                    .find(|rule| rule.table == table)
                    .unwrap_or(&EQUAL);
                compare_table(
                    &mut source,
                    &mut restored,
                    (table.as_str(), a),
                    rule,
                    last_write,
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
        result.unexplained += 1;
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
        result.unexplained += 1;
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
    rule: &'static Rule,
    last_write: Option<i64>,
    result: &mut Comparison,
    write: &mut dyn FnMut(String) -> std::io::Result<()>,
) -> Result<(), CompareError> {
    let read = |_| CompareError::Read(table.to_owned());
    let ours = rows_sql(table, relation, rule, true, last_write);
    let theirs = rows_sql(table, relation, rule, false, last_write);
    let mut ours = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(ours)).fetch(&mut **source);
    let mut theirs = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(theirs)).fetch(&mut **restored);
    let mut a = ours.try_next().await.map_err(read)?;
    let mut b = theirs.try_next().await.map_err(read)?;
    let cleared = rule.cleared && b.is_none();
    loop {
        let order = match (&a, &b) {
            (None, None) => return Ok(()),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(x), Some(y)) => x.row_key.cmp(&y.row_key),
        };
        let (row, kind, explained) = match (order, &a, &b) {
            (Ordering::Less, Some(x), _) => (x, Kind::Missing, cleared),
            (Ordering::Greater, _, Some(y)) => (y, Kind::Extra, y.recovered && y.holds),
            (_, Some(x), Some(y)) => {
                let same = x.digest == y.digest;
                if same && x.height == y.height && y.holds {
                    result.rows += 1;
                    a = ours.try_next().await.map_err(read)?;
                    b = theirs.try_next().await.map_err(read)?;
                    continue;
                }
                let risen = same && y.height > x.height && (y.recovered || rule.recovery.is_none());
                let changed = x.changed.as_ref() == Some(&y.digest);
                (x, Kind::Different, (risen || changed) && y.holds)
            }
            _ => return Ok(()),
        };
        if explained {
            let entry = (table.to_owned(), kind);
            result.explained.entry(entry).or_insert((0, rule.reason)).0 += 1;
        } else {
            result.unexplained += 1;
            write(format!(
                "{} {table} {}",
                kind.name(),
                shown_key(&relation.key, &row.row_key)
            ))?;
        }
        if kind != Kind::Extra {
            result.rows += 1;
            a = ours.try_next().await.map_err(read)?;
        }
        if kind != Kind::Missing {
            b = theirs.try_next().await.map_err(read)?;
        }
    }
}

impl Comparison {
    /// The totals, one line each, without any key.
    #[must_use]
    pub fn summary(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "compared {} tables with {} rows, and {} sequences",
            self.tables, self.rows, self.sequences
        )];
        for ((table, kind), (count, reason)) in &self.explained {
            lines.push(format!(
                "explained: {count} {} in {table}: {reason}",
                kind.name()
            ));
        }
        lines.push(if self.unexplained == 0 {
            "EQUAL: no row went back to an earlier state".to_owned()
        } else {
            format!(
                "NOT EQUAL: {} differences without a reason. Keep the bot off",
                self.unexplained
            )
        });
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::restored::ACTOR_PREFIX;
    use two_bot_core::backup::dump::CLEARED_EXCLUDED_TABLES;
    use two_bot_core::backup::dump_file::is_destination_owned;

    #[test]
    fn keys_show_ids_and_dates_but_no_words() {
        let columns = ["guild_id", "name", "day", "place"].map(str::to_owned);
        let shown = shown_key(&columns, r#"["1773", "secret\nword", "2026-12-28", 4]"#);
        let (start, rest) = shown.split_once(" name=sha256:").unwrap();
        assert_eq!(start, "guild_id=1773");
        assert_eq!(&rest[16..], " day=2026-12-28 place=4");
        assert!(!shown.contains("secret") && !shown.contains('\n'));
        let line = shown_key(&["id".to_owned()], r#"["a\nmissing table x"]"#);
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn a_table_has_one_rule_and_every_exception_a_reason() {
        let tables: BTreeSet<&str> = RULES.iter().map(|rule| rule.table).collect();
        assert_eq!(tables.len(), RULES.len());
        for rule in RULES {
            let excuses = !rule.may_become.is_empty()
                || rule.rises.is_some()
                || rule.recovery.is_some()
                || rule.cleared;
            assert_eq!(excuses, !rule.reason.is_empty(), "{}", rule.table);
        }
    }

    /// The rules name what other code does. Here they have to agree with it.
    #[test]
    fn every_rule_stands_for_the_code_that_makes_the_difference() {
        for rule in RULES {
            for column in rule.becomes.iter().map(|(column, _)| column) {
                let owned = is_destination_owned(rule.table, column);
                assert!(owned || rule.table == "gateway_onboarding_jobs", "{column}");
            }
            if rule.cleared && rule.table != "gateway_starts" {
                assert!(
                    CLEARED_EXCLUDED_TABLES.contains(&rule.table),
                    "{}",
                    rule.table
                );
            }
            if rule.table == "privacy_opt_out_audit" {
                let actor = format!("starts_with(actor, '{ACTOR_PREFIX}')");
                assert_eq!(rule.recovery, Some(("opted_out_at", actor.as_str())));
            }
        }
    }
}
