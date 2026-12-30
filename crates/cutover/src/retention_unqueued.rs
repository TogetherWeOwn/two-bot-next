//! Finds servers that have purgeable data and no queued purge (#3534).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use sqlx::PgPool;

use crate::retention::{guild_purge_predicate, guild_purge_tables};

const NO_SERVER_INDEX: &[&str] = &[
    "event_voice_sessions",
    "internal_action_log",
    "internal_idempotency",
    "lfg_posts",
    "moderation_scheduled_unbans",
    "scheduled_messages",
];

const RAW_CAPTURES: &str = "event_store";
const RAW_CAPTURES_INDEXED: &str = "SELECT EXISTS (SELECT FROM pg_index
    WHERE indexrelid = to_regclass('idx_event_store_guild_id')
      AND indrelid = to_regclass('event_store') AND indisvalid AND indpred IS NULL
      AND pg_get_indexdef(indexrelid) ~ ' USING btree [(]guild_id[,)]')";

const VOICE_PRESENCE: &str =
    "SELECT guild_id FROM scheduled_events JOIN event_voice_presence USING (event_id)";

/// Has no `Debug`, so that no log can print the server IDs.
pub struct Unqueued {
    pub servers: Vec<String>,
    /// `false` without a usable index on the server of `event_store`, which is then not
    /// read. `servers` can lack some in that case.
    pub complete: bool,
}

fn query(raw_captures: bool) -> String {
    let mut held = VOICE_PRESENCE.to_owned();
    for table in guild_purge_tables() {
        let rows = guild_purge_predicate(&table);
        let covered_by_parent = !rows.starts_with("guild_id = $1");
        if covered_by_parent || (table == RAW_CAPTURES && !raw_captures) {
            continue;
        }
        let purges_every_row = matches!(rows.as_str(), "guild_id = $1" | "guild_id = $1::bigint");
        let servers = if !purges_every_row || NO_SERVER_INDEX.contains(&table.as_str()) {
            let rows = rows.replace("$1", &format!("{table}.guild_id"));
            format!("SELECT DISTINCT guild_id FROM {table} WHERE {rows}")
        } else {
            format!(
                "(WITH RECURSIVE held(guild) AS (
                    SELECT min(guild_id) FROM {table} UNION ALL
                    SELECT (SELECT min(guild_id) FROM {table} WHERE guild_id > held.guild)
                    FROM held WHERE held.guild IS NOT NULL
                 ) SELECT guild::text FROM held WHERE guild IS NOT NULL)"
            )
        };
        write!(held, " UNION ALL {servers}").expect("a String takes every write");
    }
    format!(
        "SELECT DISTINCT guild_id FROM ({held}) AS held WHERE NOT EXISTS (
             SELECT FROM retention_guild_purge_queue AS queue WHERE queue.guild_id = held.guild_id)"
    )
}

pub async fn read(pool: &PgPool) -> Result<Unqueued, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    // With JIT this read took 2.7 s instead of 0.14 s (3 synthetic servers, 3.2 GB).
    sqlx::raw_sql(
        "SET LOCAL statement_timeout = '5s'; SET LOCAL lock_timeout = '1s'; SET LOCAL jit = off",
    )
    .execute(&mut *tx)
    .await?;
    let complete = sqlx::query_scalar(RAW_CAPTURES_INDEXED)
        .fetch_one(&mut *tx)
        .await?;
    let servers = sqlx::query_scalar(sqlx::AssertSqlSafe(query(complete)))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Unqueued { servers, complete })
}

/// A restore must see every row, including captures without a guild index.
/// Allow longer than the online check, but stop on a blocked or slow table.
pub(crate) const RESTORE_SCAN: &str =
    "SET LOCAL statement_timeout = '2min'; SET LOCAL lock_timeout = '1s';
     SET LOCAL row_security = off; SET LOCAL jit = off";

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("timed out reading {0} for server purges. Check for locks or a slow scan and retry")]
    Timeout(String),
    #[error("database error (details redacted)")]
    Database(#[from] sqlx::Error),
}

impl ScanError {
    pub(crate) fn reading(table: &str, error: sqlx::Error) -> Self {
        let code = error.as_database_error().and_then(|e| e.code());
        match code.as_deref() {
            Some("55P03" | "57014") => Self::Timeout(table.to_owned()),
            _ => Self::Database(error),
        }
    }
}

/// Which purgeable tables have rows of each server, whether its purge is queued or not.
pub async fn tables_by_server(
    pool: &PgPool,
) -> Result<HashMap<String, HashSet<String>>, ScanError> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    sqlx::raw_sql(RESTORE_SCAN).execute(&mut *tx).await?;
    let mut held: HashMap<String, HashSet<String>> = HashMap::new();
    let mut read = vec![("event_voice_presence".to_owned(), VOICE_PRESENCE.to_owned())];
    for table in guild_purge_tables() {
        let rows = guild_purge_predicate(&table);
        if rows.starts_with("guild_id = $1") {
            let rows = rows.replace("$1", &format!("{table}.guild_id"));
            let servers = format!("SELECT DISTINCT guild_id::text FROM {table} WHERE {rows}");
            read.push((table, servers));
        }
    }
    for (table, servers) in read {
        let servers: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(servers))
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| ScanError::reading(&table, e))?;
        for server in servers {
            held.entry(server).or_default().insert(table.clone());
        }
    }
    tx.commit().await?;
    Ok(held)
}
