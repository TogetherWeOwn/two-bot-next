//! Which servers have data that a purge would delete, but no queued purge (#3534)?
//!
//! Discord can fail to deliver a removal, and then nothing queues the purge. Only the
//! data still shows it. This reads and never writes. The caller compares the answer with
//! the servers the bot is in. It must not log an ID, and nothing may be queued or
//! deleted because a server is in the answer.

use std::fmt::Write as _;
use std::sync::LazyLock;

use sqlx::PgPool;

use crate::retention::{guild_purge_predicate, guild_purge_tables};

/// Read in full, once: a purge spares some of their rows, or they have no index that
/// starts with the server.
const SCANNED: &[&str] = &[
    "event_voice_sessions",
    "internal_action_log",
    "internal_idempotency",
    "lfg_posts",
    "moderation_channel_executions",
    "moderation_idempotency",
    "moderation_scheduled_unbans",
    "scheduled_messages",
];

/// Not read. It is the largest table, no index has the server, and policy v12 keeps its
/// rows for 13 months. The bot writes only the configured server's events to it, and that
/// server has an alert of its own.
const SKIPPED: &str = "event_store";

/// A purge deletes the voice presence of an event but keeps the event, which alone has
/// the server.
const VOICE_PRESENCE: &str = "
SELECT guild_id FROM scheduled_events JOIN event_voice_presence USING (event_id)";

static QUERY: LazyLock<String> = LazyLock::new(|| {
    let mut held = VOICE_PRESENCE.to_owned();
    for table in guild_purge_tables() {
        let rows = guild_purge_predicate(&table);
        // The other tables have no server. Their parents do, and are in the list too.
        if table == SKIPPED || !rows.starts_with("guild_id = $1") {
            continue;
        }
        let servers = if SCANNED.contains(&table.as_str()) {
            let rows = rows.replace("$1", &format!("{table}.guild_id"));
            format!("SELECT DISTINCT guild_id FROM {table} WHERE {rows}")
        } else {
            // One index probe for each server, however many rows it has.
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
});

/// Every such server, from one snapshot.
pub async fn servers(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    // Compiling this many small scans takes 20 times as long as running them.
    sqlx::raw_sql(
        "SET LOCAL statement_timeout = '5s'; SET LOCAL lock_timeout = '1s'; SET LOCAL jit = off",
    )
    .execute(&mut *tx)
    .await?;
    let servers = sqlx::query_scalar(sqlx::AssertSqlSafe(QUERY.as_str()))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(servers)
}
