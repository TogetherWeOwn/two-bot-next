//! Postgres persistence for custom commands and the shared automation audit log.
//!
//! Mirrors legacy `src/automations/store.ts`. Validation and outcome decisions
//! live in `custom_commands`; this module only binds values and maps rows.
//! Capacity reads, writes and audit can share a transaction holding the guild
//! advisory lock. Audit records contain ids/outcomes, never member content.

use std::time::Duration;

use sqlx::{Executor, PgConnection, Postgres, Row};

use super::custom_commands::{AuditRecord, StoredCommand};

/// Append an audit fact. The caller supplies the id and ISO-8601 UTC timestamp.
pub async fn audit<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    record: &AuditRecord,
    id: &str,
    at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO automation_audit_log (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz)",
    )
    .bind(id)
    .bind(&record.guild_id)
    .bind(&record.actor_id)
    .bind(&record.action)
    .bind(&record.target_key)
    .bind(&record.outcome)
    .bind(&record.reason)
    .bind(at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Append an immutable audit fact once. Concurrent/replayed slash outcomes
/// retain the first row, including its timestamp; other SQL failures propagate.
/// This deduplicates facts, not Discord execution or delivery attempts.
pub async fn audit_once<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    record: &AuditRecord,
    id: &str,
    at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO automation_audit_log (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(&record.guild_id)
    .bind(&record.actor_id)
    .bind(&record.action)
    .bind(&record.target_key)
    .bind(&record.outcome)
    .bind(&record.reason)
    .bind(at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Read one audit fact's `(outcome, reason)` by id. Replay paths use this to
/// return the first result verbatim; `Ok(None)` means no such row (a receipt
/// predating the summary row, or a rolled-back apply that never committed).
pub async fn load_audit(
    pool: &sqlx::PgPool,
    id: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT outcome, reason FROM automation_audit_log WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Record a text invocation that waits for its turn to be answered. False if a send
/// was already permitted for it by [`start_text_attempt`].
///
/// A `queued` attempt was never sent, whatever became of the process that wrote it, so
/// a repeat of the same message may wait again. The repeat moves `created_at` to
/// `at_iso`, never back, so [`text_attempt_holding_cooldown`] counts it in every process.
/// After [`start_text_attempt`] nothing moves it. Older versions of the bot refuse every
/// existing attempt.
pub async fn queue_text_attempt<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    actor_id: &str,
    name: &str,
    message_id: u64,
    at_iso: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO automation_audit_log AS attempt
           (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
         VALUES ($1, $2, $3, 'command.text_attempt', $4, 'unknown', 'queued', $5::text::timestamptz)
         ON CONFLICT (id) DO UPDATE SET created_at = GREATEST(attempt.created_at, excluded.created_at)
           WHERE attempt.reason = 'queued'",
    )
    .bind(format!("custom:text:attempt:{message_id}"))
    .bind(guild_id)
    .bind(actor_id)
    .bind(name)
    .bind(at_iso)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Permanently reserve one queued text invocation before any Discord POST. Of all
/// concurrent/replayed attempts exactly one gets true, even after Discord's nonce
/// window expires. Commit before sending, NOT in a transaction that could roll
/// back afterwards. An error/unknown commit result never permits a send.
///
/// The reservation is intentionally not a lease: crashes may lose a reply, but must
/// never replay an unknown external mutation. The caller appends a separate
/// command.run result when known; a `delivery_pending` attempt alone means unknown.
pub async fn start_text_attempt<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    message_id: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE automation_audit_log SET reason = 'delivery_pending'
         WHERE id = $1 AND reason = 'queued'",
    )
    .bind(format!("custom:text:attempt:{message_id}"))
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// The message of this actor's latest other text attempt less than `cooldown` away, and
/// how long after `at_iso` its cooldown ends.
///
/// Each process keeps its own cooldown in memory. A restart clears it, and two
/// connected processes do not share it. The lock makes processes take turns until
/// `tx` ends, so queue the attempt in the same transaction.
pub async fn text_attempt_holding_cooldown(
    tx: &mut PgConnection,
    guild_id: &str,
    actor_id: &str,
    message_id: u64,
    at_iso: &str,
    cooldown: Duration,
) -> Result<Option<(u64, Duration)>, sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("custom:text:attempt:{guild_id}:{actor_id}"))
        .execute(&mut *tx)
        .await?;
    let holder: Option<(i64, f64)> = sqlx::query_as(
        "SELECT split_part(id, ':', 4)::bigint,
                extract(epoch FROM created_at - $4::text::timestamptz)::float8 + $5
         FROM automation_audit_log
         WHERE guild_id = $1 AND actor_id = $2 AND action = 'command.text_attempt' AND id <> $3
           AND created_at > $4::text::timestamptz - make_interval(secs => $5)
           AND created_at < $4::text::timestamptz + make_interval(secs => $5)
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(guild_id)
    .bind(actor_id)
    .bind(format!("custom:text:attempt:{message_id}"))
    .bind(at_iso)
    .bind(cooldown.as_secs_f64())
    .fetch_optional(tx)
    .await?;
    Ok(holder.map(|(message, left)| {
        let left = Duration::try_from_secs_f64(left).unwrap_or_default();
        (message.cast_unsigned(), left)
    }))
}

fn map_command(row: &sqlx::postgres::PgRow) -> StoredCommand {
    StoredCommand {
        guild_id: row.get("guild_id"),
        name: row.get("name"),
        description: row.get("description"),
        template: row.get("template"),
        text_trigger: row.get("text_trigger"),
        enabled: row.get("enabled"),
    }
}

// sqlx 0.9 audits dynamic SQL (SqlSafeStr). Statements stay literals; only
// values ride bind parameters.
macro_rules! select_commands {
    ($where:literal) => {
        concat!(
            "SELECT guild_id, name, description, template, text_trigger, enabled ",
            "FROM automation_commands ",
            $where
        )
    };
}

/// All definitions for one guild, ascending by name.
pub async fn list_commands<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
) -> Result<Vec<StoredCommand>, sqlx::Error> {
    let rows = sqlx::query(select_commands!("WHERE guild_id = $1 ORDER BY name"))
        .bind(guild_id)
        .fetch_all(executor)
        .await?;
    Ok(rows.iter().map(map_command).collect())
}

/// One definition by name.
pub async fn get_command<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    name: &str,
) -> Result<Option<StoredCommand>, sqlx::Error> {
    let row = sqlx::query(select_commands!("WHERE guild_id = $1 AND name = $2"))
        .bind(guild_id)
        .bind(name)
        .fetch_optional(executor)
        .await?;
    Ok(row.as_ref().map(map_command))
}

/// Enabled definition mapped to the first `!trigger` token, case-insensitively.
pub async fn find_text_trigger<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    trigger: &str,
) -> Result<Option<StoredCommand>, sqlx::Error> {
    let row = sqlx::query(select_commands!(
        "WHERE guild_id = $1 AND enabled AND lower(text_trigger) = lower($2)"
    ))
    .bind(guild_id)
    .bind(trigger)
    .fetch_optional(executor)
    .await?;
    Ok(row.as_ref().map(map_command))
}

/// Any definition holding a trigger, including a disabled one (import checks).
pub async fn get_command_by_text_trigger<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    trigger: &str,
) -> Result<Option<StoredCommand>, sqlx::Error> {
    let row = sqlx::query(select_commands!(
        "WHERE guild_id = $1 AND lower(text_trigger) = lower($2)"
    ))
    .bind(guild_id)
    .bind(trigger)
    .fetch_optional(executor)
    .await?;
    Ok(row.as_ref().map(map_command))
}

/// Upsert a validated definition, preserving its original creator/timestamp.
/// The unique trigger index protects against competing definitions.
pub async fn put_command<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    row: &StoredCommand,
    created_by: &str,
    updated_by: &str,
    created_at_iso: &str,
    updated_at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO automation_commands
           (guild_id, name, description, template, text_trigger, enabled,
            created_by, created_at, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz, $9, $10::text::timestamptz)
         ON CONFLICT (guild_id, name) DO UPDATE SET
           description  = excluded.description,
           template     = excluded.template,
           text_trigger = excluded.text_trigger,
           enabled      = excluded.enabled,
           updated_by   = excluded.updated_by,
           updated_at   = excluded.updated_at",
    )
    .bind(&row.guild_id)
    .bind(&row.name)
    .bind(&row.description)
    .bind(&row.template)
    .bind(&row.text_trigger)
    .bind(row.enabled)
    .bind(created_by)
    .bind(created_at_iso)
    .bind(updated_by)
    .bind(updated_at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Flip one definition's enabled flag, preserving every other column. The
/// caller holds the guild lifecycle lock and audits the transition in the
/// same transaction, so a failed audit rolls the flip back.
pub async fn set_command_enabled<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    name: &str,
    enabled: bool,
    updated_by: &str,
    updated_at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE automation_commands
         SET enabled = $3, updated_by = $4, updated_at = $5::text::timestamptz
         WHERE guild_id = $1 AND name = $2",
    )
    .bind(guild_id)
    .bind(name)
    .bind(enabled)
    .bind(updated_by)
    .bind(updated_at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Create a validated definition without replacing any existing destination.
/// Fresh creator/updater provenance belongs to the cloning actor, not the source.
/// The caller holds the guild lock and commits the audit in this transaction.
pub async fn create_command<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    row: &StoredCommand,
    actor: &str,
    at_iso: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO automation_commands
           (guild_id, name, description, template, text_trigger, enabled,
            created_by, created_at, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz, $7, $8::text::timestamptz)
         ON CONFLICT (guild_id, name) DO NOTHING",
    )
    .bind(&row.guild_id)
    .bind(&row.name)
    .bind(&row.description)
    .bind(&row.template)
    .bind(&row.text_trigger)
    .bind(row.enabled)
    .bind(actor)
    .bind(at_iso)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Patch one definition's editable columns, preserving name, creator,
/// creation time and the enabled flag. The caller holds the guild lifecycle
/// lock and audits the edit in the same transaction, so a failed audit rolls
/// the patch back.
pub async fn update_command_fields<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    row: &StoredCommand,
    updated_by: &str,
    updated_at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE automation_commands
         SET description = $3, template = $4, text_trigger = $5,
             updated_by = $6, updated_at = $7::text::timestamptz
         WHERE guild_id = $1 AND name = $2",
    )
    .bind(&row.guild_id)
    .bind(&row.name)
    .bind(&row.description)
    .bind(&row.template)
    .bind(&row.text_trigger)
    .bind(updated_by)
    .bind(updated_at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Delete one definition; true when a row went away.
pub async fn delete_command<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    name: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM automation_commands WHERE guild_id = $1 AND name = $2")
        .bind(guild_id)
        .bind(name)
        .execute(executor)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Record that one guild's saved definitions are not yet reflected in the
/// published registry. One row per guild: a repeated publication failure
/// keeps the first marker (and its timestamp) instead of stacking work.
/// Call with the pool (autocommit) after the failed publication, never in
/// the already-committed mutation's transaction.
pub async fn mark_registry_resync_pending<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
    at_iso: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO automation_command_registry_resync (guild_id, requested_at)
         VALUES ($1, $2::text::timestamptz)
         ON CONFLICT (guild_id) DO NOTHING",
    )
    .bind(guild_id)
    .bind(at_iso)
    .execute(executor)
    .await?;
    Ok(())
}

/// Drop one guild's pending-publication marker after a confirmed full-set
/// publication. Clearing an absent marker is a no-op, and other guilds'
/// markers are never touched.
pub async fn clear_registry_resync_pending<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM automation_command_registry_resync WHERE guild_id = $1")
        .bind(guild_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// Whether one guild has a pending-publication marker. Reconnect handling
/// consults this before republishing; callers treat an error as no pending
/// work, so a store outage keeps reconnects publication-free instead of
/// forcing redundant PUTs.
pub async fn is_registry_resync_pending<'c>(
    executor: impl Executor<'c, Database = Postgres>,
    guild_id: &str,
) -> Result<bool, sqlx::Error> {
    let pending = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM automation_command_registry_resync WHERE guild_id = $1)",
    )
    .bind(guild_id)
    .fetch_one(executor)
    .await?;
    Ok(pending)
}

/// Serialize a guild's capacity check + write inside the supplied transaction.
/// Unrelated guilds use different advisory keys.
pub async fn lock_command_capacity(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    guild_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("automation_commands:{guild_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}
