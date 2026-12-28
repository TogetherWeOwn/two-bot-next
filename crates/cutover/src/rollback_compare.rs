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
//! Both databases are only read, each in one snapshot. Rows are compared by digest,
//! and only keys are printed.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use futures_util::TryStreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use thiserror::Error;

use crate::legacy_verify::{read_only_transaction, VerifyError};
use crate::member_erasure;

/// What may differ in one table. Everything else has to be equal. The expressions are
/// SQL over the row `t` and give the JSON that is compared.
struct Rule {
    table: &'static str,
    /// What the source row has to look like after a restore.
    source: &'static str,
    restored: &'static str,
    /// Another accepted form of the source row, counted as explained.
    or_source: Option<&'static str>,
    /// A time that may be later in the restored database, but never earlier.
    not_before: Option<&'static str>,
    /// Rows that only the source has are explained.
    may_miss: bool,
    /// Rows that only the restored database has are explained.
    may_add: bool,
    reason: &'static str,
}

const ROW: &str = "to_jsonb(t)";

const EQUAL: Rule = Rule {
    table: "",
    source: ROW,
    restored: ROW,
    or_source: None,
    not_before: None,
    may_miss: false,
    may_add: false,
    reason: "",
};

const RULES: &[Rule] = &[
    // The proofs must be gone, whatever the source says. See `end_stay_proofs`.
    Rule {
        table: "members",
        source: r#"to_jsonb(t) || '{"stay_proven": false}'"#,
        restored: "to_jsonb(t) || jsonb_build_object('stay_proven', t.stay_proven IS TRUE)",
        ..EQUAL
    },
    Rule {
        table: "gateway_sessions",
        source: r#"to_jsonb(t) || '{"verified_checkpoint": null}'"#,
        ..EQUAL
    },
    Rule {
        table: "gateway_onboarding_jobs",
        source: r#"to_jsonb(t) || jsonb_build_object('payload',
            regexp_replace(t.payload, ',"proven_join_ms":[0-9]+', ''))"#,
        ..EQUAL
    },
    // The restored database gives these values itself. See `DESTINATION_OWNED_COLUMNS`.
    Rule {
        table: "guild_settings",
        source: "to_jsonb(t) - 'cas_version'",
        restored: "to_jsonb(t) - 'cas_version'",
        ..EQUAL
    },
    Rule {
        table: "retention_guild_purge_queue",
        source: "to_jsonb(t) - 'removal_id'",
        restored: "to_jsonb(t) - 'removal_id'",
        ..EQUAL
    },
    // When a migration ran. Which ones ran, and their checksums, has to be equal.
    Rule {
        table: "_sqlx_migrations",
        source: "to_jsonb(t) - '{installed_on,execution_time}'::text[]",
        restored: "to_jsonb(t) - '{installed_on,execution_time}'::text[]",
        ..EQUAL
    },
    Rule {
        table: "_two_bot_migrations",
        source: "to_jsonb(t) - '{installed_on,execution_time}'::text[]",
        restored: "to_jsonb(t) - '{installed_on,execution_time}'::text[]",
        ..EQUAL
    },
    // The same change that `restore` makes. An unban that the source has finished is
    // not covered: that one would run twice.
    Rule {
        table: "moderation_scheduled_unbans",
        or_source: Some(
            r#"to_jsonb(t) || CASE WHEN t.state IN ('staged', 'pending', 'running')
                THEN jsonb_build_object('state', 'quarantined',
                    'dispatch_uncertain', t.dispatch_uncertain OR t.state = 'running')
                ELSE '{}' END"#,
        ),
        reason: "the restore quarantined these open unbans, so they cannot run. Settle them with docs/moderation-disable-preflight.md",
        ..EQUAL
    },
    Rule {
        table: "steam_member_erasure_fences",
        source: "to_jsonb(t) - 'erased_at'",
        restored: "to_jsonb(t) - 'erased_at'",
        not_before: Some("erased_at"),
        may_add: true,
        reason: "a repeated erasure sets a later cutoff",
        ..EQUAL
    },
    Rule {
        table: "music_member_erasure_fences",
        source: "to_jsonb(t) - 'fenced_at'",
        restored: "to_jsonb(t) - 'fenced_at'",
        not_before: Some("fenced_at"),
        may_add: true,
        reason: "a repeated erasure sets a later cutoff",
        ..EQUAL
    },
    Rule {
        table: "privacy_opt_out_audit",
        may_add: true,
        reason: "receipts of the opt-outs that repeat-privacy repeated",
        ..EQUAL
    },
    Rule {
        table: "member_erasure_audit",
        may_add: true,
        reason: "receipts of the erasures that were repeated",
        ..EQUAL
    },
    Rule {
        table: "steam_member_games",
        may_miss: true,
        reason: "a restore clears this snapshot, and the bot fetches it again",
        ..EQUAL
    },
    Rule {
        table: "steam_member_links",
        may_miss: true,
        reason: "a restore clears this snapshot, and the bot fetches it again",
        ..EQUAL
    },
    Rule {
        table: "music_play_history",
        may_miss: true,
        reason: "a restore drops recent plays",
        ..EQUAL
    },
    Rule {
        table: "voice_heat_hours",
        may_miss: true,
        reason: "a restore clears these derived counts",
        ..EQUAL
    },
    // From #3770. Not `may_add`: then the gateway already ran on the restored database.
    Rule {
        table: "gateway_starts",
        may_miss: true,
        reason: "a restore clears this mark, and the bot sets it again when it starts",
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

async fn catalog(tx: &mut Transaction<'_, Postgres>) -> Result<Catalog, CompareError> {
    let relations: Vec<(String, bool, Vec<String>, String)> = sqlx::query_as(
        "SELECT c.relname::text, c.relkind = 'S',
                ARRAY(SELECT a.attname::text
                      FROM pg_index i
                      CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(attnum, place)
                      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
                      WHERE i.indrelid = c.oid AND i.indisprimary ORDER BY k.place),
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
    for (name, is_sequence, key, columns) in relations {
        if is_sequence {
            catalog.sequences.insert(name);
        } else {
            catalog.tables.insert(name, Relation { key, columns });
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

const LEAVING: &str = "the member asked for deletion, which the source has not done yet";

/// Members whose requested deletion is still open in the source. `repeat-privacy` has
/// already done it in the restored database.
async fn open_deletions(
    source: &mut Transaction<'_, Postgres>,
    tables: &Catalog,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    if !tables.tables.contains_key("retention_deletion_requests") {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT DISTINCT guild_id, user_id FROM public.retention_deletion_requests
         WHERE status = 'pending'",
    )
    .fetch_all(&mut **source)
    .await
}

/// Keys of the source rows that these deletions take away. Without the request itself,
/// or nobody would finish it, and without moderation, where a missing row can be an
/// unban that is still owed.
async fn leaving_keys(
    source: &mut Transaction<'_, Postgres>,
    table: &str,
    key: &[String],
    members: &[(String, String)],
) -> Result<HashSet<String>, sqlx::Error> {
    let mut keys = HashSet::new();
    if members.is_empty()
        || key.is_empty()
        || table.starts_with("moderation_")
        || table == "retention_deletion_requests"
    {
        return Ok(keys);
    }
    let plan = member_erasure::plan();
    let Some(entry) = plan.tables.iter().find(|entry| entry.table == table) else {
        return Ok(keys);
    };
    let sql = format!(
        "SELECT {} FROM public.{name} t WHERE t.ctid IN
             (SELECT {name}.ctid FROM public.{name} WHERE {})",
        key_sql(key),
        entry.predicate,
        name = quoted(table)
    );
    for (guild, member) in members {
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
            .bind(guild)
            .bind(member)
            .fetch_all(&mut **source)
            .await?;
        keys.extend(found);
    }
    Ok(keys)
}

/// Key, digest, digest of the other accepted form, and the time that may be later.
type Row = (String, Vec<u8>, Option<Vec<u8>>, Option<i64>);

/// One row per table row in key order, the same order on every server. A table without
/// a primary key goes by the digest, so a changed row is one missing and one extra.
fn rows_sql(
    table: &str,
    key: &[String],
    row: &str,
    or: Option<&str>,
    time: Option<&str>,
) -> String {
    let digest = |row: &str| format!("sha256(convert_to(({row})::text, 'UTF8'))");
    let key = if key.is_empty() {
        format!("encode({}, 'hex')", digest(row))
    } else {
        key_sql(key)
    };
    let or = or.map_or_else(|| "NULL::bytea".to_owned(), digest);
    let time = time.map_or_else(
        || "NULL::bigint".to_owned(),
        |column| {
            format!(
                "(extract(epoch FROM t.{}) * 1000000)::bigint",
                quoted(column)
            )
        },
    );
    format!(
        "SELECT * FROM (SELECT {key} AS row_key, {}, {or}, {time} FROM public.{} t) rows
         ORDER BY row_key COLLATE \"C\"",
        digest(row),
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

/// The next value a sequence gives, counted in the direction in which it runs.
async fn sequence_position(
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
) -> Result<(i64, i64), sqlx::Error> {
    let relation = format!("public.{}", quoted(name));
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT last_value, (last_value + CASE WHEN is_called THEN s.seqincrement ELSE 0 END)
                            * sign(s.seqincrement)::bigint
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
    let leaving = open_deletions(&mut source, &here).await?;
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
                let relation = (table.as_str(), a.key.as_slice());
                compare_table(
                    &mut source,
                    &mut restored,
                    relation,
                    rule,
                    &leaving,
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
            let (last, next) = sequence_position(&mut source, name).await.map_err(read)?;
            let (_, restored_next) = sequence_position(&mut restored, name).await.map_err(read)?;
            if restored_next >= next {
                continue;
            }
            format!("behind sequence {name}: the source is at {last}")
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
    (table, key): (&str, &[String]),
    rule: &'static Rule,
    leaving: &[(String, String)],
    result: &mut Comparison,
    write: &mut dyn FnMut(String) -> std::io::Result<()>,
) -> Result<(), CompareError> {
    let read = |_| CompareError::Read(table.to_owned());
    let leaving = leaving_keys(source, table, key, leaving)
        .await
        .map_err(read)?;
    let mut ours = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(rows_sql(
        table,
        key,
        rule.source,
        rule.or_source,
        rule.not_before,
    )))
    .fetch(&mut **source);
    let mut theirs = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(rows_sql(
        table,
        key,
        rule.restored,
        None,
        rule.not_before,
    )))
    .fetch(&mut **restored);
    let mut a = ours.try_next().await.map_err(read)?;
    let mut b = theirs.try_next().await.map_err(read)?;
    let reason = |accepted: bool| accepted.then_some(rule.reason);
    loop {
        let order = match (&a, &b) {
            (None, None) => return Ok(()),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(x), Some(y)) => x.0.cmp(&y.0),
        };
        let (row, kind, explained) = match (order, &a, &b) {
            (Ordering::Less, Some(x), _) if !rule.may_miss && leaving.contains(&x.0) => {
                (x, Kind::Missing, Some(LEAVING))
            }
            (Ordering::Less, Some(x), _) => (x, Kind::Missing, reason(rule.may_miss)),
            (Ordering::Greater, _, Some(y)) => (y, Kind::Extra, reason(rule.may_add)),
            (_, Some(x), Some(y)) if x.1 == y.1 && x.3 == y.3 => {
                result.rows += 1;
                a = ours.try_next().await.map_err(read)?;
                b = theirs.try_next().await.map_err(read)?;
                continue;
            }
            (_, Some(x), Some(y)) => {
                let later = x.1 == y.1 && y.3 > x.3;
                let accepted = later || x.2.as_ref() == Some(&y.1);
                (x, Kind::Different, reason(accepted))
            }
            _ => return Ok(()),
        };
        if let Some(reason) = explained {
            let entry = (table.to_owned(), kind);
            result.explained.entry(entry).or_insert((0, reason)).0 += 1;
        } else {
            result.unexplained += 1;
            write(format!(
                "{} {table} {}",
                kind.name(),
                shown_key(key, &row.0)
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
            let excuses = rule.or_source.is_some()
                || rule.not_before.is_some()
                || rule.may_miss
                || rule.may_add;
            assert_eq!(excuses, !rule.reason.is_empty(), "{}", rule.table);
        }
    }
}
