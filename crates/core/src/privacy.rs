//! Guild-scoped privacy gate: per-user opt-out suppression plus per-guild
//! analytics ingestion toggles.
//!
//! Suppression is keyed on the `(guild_id, member_id)` pair and is never
//! global: a suppressed member stops per-user persistence in the opting guild
//! only, while other members' rows and guild aggregates keep counting.
//! Removing the suppression row (opt-back-in) restores persistence.
//!
//! The toggles disable ingestion per analytics family, per guild. A missing
//! `guild_analytics_settings` row means every category is enabled, which
//! preserves the behavior from before the toggles existed:
//!
//! | Family   | Switch             | Gated event types                                    |
//! | -------- | ------------------ | ---------------------------------------------------- |
//! | Presence | `presence_enabled` | `presence_update`                                    |
//! | Activity | `activity_enabled` | `first/second/third_message`                        |
//! | Voice    | `voice_enabled`    | `voice_session_start/end`, `first_voice_session`     |
//!
//! Every other event type (joins, leaves, gate clears, onboarding prompts,
//! invite clicks, routing) still persists: those rows serve
//! safety/moderation and onboarding delivery, not analytics. Membership
//! lifecycle rows in particular stay unconditional so a disabled analytics
//! category can never blind moderation to a join or a leave.
//!
//! Both checks fail closed: a database error propagates to the caller, and
//! the sync store seams surface it as a panic rather than silently writing
//! per-user rows for a member who opted out.

use sqlx::{PgConnection, Pool, Postgres};

pub use crate::analytics_family::{
    category_of_event, community_category, toggle_column, AnalyticsCategory,
};

/// Message returned when a guild's gateway session record changed outside this
/// process (erasure, restore, import, or takeover).
pub const RECORD_CHANGED_MESSAGE: &str = "record changed from outside; checkpoint unchanged";

/// Construct the typed error matching `GatewaySessionStore::record_changed`.
#[must_use]
pub fn record_changed_error() -> sqlx::Error {
    sqlx::Error::InvalidArgument(RECORD_CHANGED_MESSAGE.into())
}

/// True when `error` is [`record_changed_error`].
#[must_use]
pub fn is_record_changed(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::InvalidArgument(message) if message.to_string() == RECORD_CHANGED_MESSAGE)
}

/// Expected row state inside `gateway_sessions` that a side write must verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedRecord {
    pub session_id: String,
    pub mark: Option<String>,
    /// Own rows require an exact mark match; another bot's row may have moved
    /// on as long as it does not carry a replay mark.
    pub own: bool,
}

/// Snapshot of a guild's gateway session guard, carried into side writes so
/// each write can take the shared `member_erasure` advisory lock and verify
/// `gateway_sessions` inside its own transaction without a separate hold round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRecordGuard {
    pub guild_id: String,
    pub shard_id: i32,
    pub stride: i32,
    /// `None` corresponds to `Row::Unread` / `Row::Next(None)`.
    pub expected: Option<ExpectedRecord>,
}

/// Take the shared guild `member_erasure` advisory lock until the transaction
/// ends. Matches `member_erasure::hold_off` and must precede table locks.
pub async fn hold_erasure_lock_in(
    connection: &mut PgConnection,
    guild_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(format!("member_erasure:{guild_id}"))
        .execute(connection)
        .await?;
    Ok(())
}

/// Acquire the shared guild `member_erasure` advisory lock and the member
/// privacy advisory lock in one statement, in canonical order (`member_erasure`
/// before `privacy`, both before any table lock).
pub async fn hold_erasure_and_member_lock_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0)),
                pg_advisory_xact_lock(hashtextextended($2, 0))",
    )
    .bind(format!("member_erasure:{guild_id}"))
    .bind(format!("privacy:{guild_id}:{member_id}"))
    .execute(connection)
    .await?;
    Ok(())
}

/// Verify that `gateway_sessions` still vouches for `guard`. Call in a fresh
/// statement after [`hold_erasure_lock_in`] (or
/// [`hold_erasure_and_member_lock_in`]) under `READ COMMITTED`.
pub async fn record_vouches_in(
    connection: &mut PgConnection,
    guard: &GatewayRecordGuard,
) -> Result<bool, sqlx::Error> {
    match &guard.expected {
        Some(expected) => {
            sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM gateway_sessions
                     WHERE guild_id = $1 AND shard_id % $3 = $2 AND session_id = $4
                       AND (
                           verified_checkpoint IS NOT DISTINCT FROM $5
                           OR (NOT $6 AND (
                               verified_checkpoint = $4 || ':' || seq::text
                               OR verified_checkpoint = $4 || ':' || seq::text || ' gap'
                           ))
                       )
                 )",
            )
            .bind(&guard.guild_id)
            .bind(guard.shard_id)
            .bind(guard.stride)
            .bind(&expected.session_id)
            .bind(expected.mark.as_deref())
            .bind(expected.own)
            .fetch_one(connection)
            .await
        }
        None => {
            sqlx::query_scalar(
                "SELECT NOT EXISTS (
                     SELECT 1 FROM gateway_sessions
                     WHERE guild_id = $1 AND shard_id = $2 AND verified_checkpoint IS NULL
                 )",
            )
            .bind(&guard.guild_id)
            .bind(guard.shard_id)
            .fetch_one(connection)
            .await
        }
    }
}

/// True when the pair holds a guild-scoped suppression row. Anonymous writes
/// (`member_id = None`) are never suppressed: there is no member to match.
pub async fn suppressed_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
) -> Result<bool, sqlx::Error> {
    let hit: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
            .bind(guild_id)
            .bind(member_id)
            .fetch_optional(&mut *connection)
            .await?;
    Ok(hit.is_some())
}

/// [`suppressed_in`] over a pool for call sites with no open transaction.
pub async fn suppressed(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<bool, sqlx::Error> {
    suppressed_in(&mut *pool.acquire().await?, guild_id, member_id).await
}

/// Order a write with this pair's opt-out and opt-in until the transaction
/// ends. Take it before any table lock, as the opt-out does.
pub async fn lock_member_change(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("privacy:{guild_id}:{member_id}"))
        .execute(connection)
        .await?;
    Ok(())
}

/// Take the pair lock, then report whether activity that began at
/// `began_at_ms` must not be stored: the member is opted out, or it began
/// before their last opt-out and would bring deleted data back.
pub async fn analytics_refused_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
    began_at_ms: i64,
) -> Result<bool, sqlx::Error> {
    lock_member_change(connection, guild_id, member_id).await?;
    // A separate statement, so it sees an opt-out that held the lock.
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
             OR EXISTS (SELECT FROM privacy_opt_out_audit
                        WHERE guild_id = $1 AND member_id = $2
                          AND opted_out_at >= to_timestamp($3::double precision / 1000))",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(began_at_ms)
    .fetch_one(connection)
    .await
}

/// True when a user-deletion request for this `(guild_id, member_id)` completed
/// at or after `began_at_ms`. Call after taking the writer's table lock under
/// `READ COMMITTED` so a deletion that committed before the lock is visible.
pub async fn deleted_since_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: &str,
    began_at_ms: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM retention_deletion_requests
                        WHERE guild_id = $1 AND user_id = $2
                          AND status = 'completed'
                          AND completed_at >= to_timestamp($3::double precision / 1000))",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(began_at_ms)
    .fetch_one(connection)
    .await
}

/// True when the event's family is disabled for the guild. Events outside
/// every family are never disabled. A missing settings row means enabled.
pub async fn category_disabled_in(
    connection: &mut PgConnection,
    guild_id: &str,
    event_type: &str,
) -> Result<bool, sqlx::Error> {
    let Some(category) = category_of_event(event_type) else {
        return Ok(false);
    };
    category_off_in(connection, guild_id, category).await
}

/// True when an analytics family is disabled for the guild, addressed by
/// family rather than by event-type string. Community-facts writers map
/// their own fact types through [`community_category`] and gate here, since
/// their wire names differ from the funnel vocabulary.
pub async fn category_off_in(
    connection: &mut PgConnection,
    guild_id: &str,
    category: AnalyticsCategory,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "SELECT {} FROM guild_analytics_settings WHERE guild_id = $1",
        toggle_column(category)
    );
    let enabled: Option<(bool,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(guild_id)
        .fetch_optional(&mut *connection)
        .await?;
    Ok(enabled.is_some_and(|(flag,)| !flag))
}

/// Extract the `inviterId` attribution from a `member_join` metadata blob.
/// String and numeric encodings both count (the funnel writes strings;
/// hand-written rows may carry numbers). `None` when the blob is absent,
/// unparsable, or carries no inviter.
#[must_use]
pub fn inviter_in_metadata(metadata: Option<&str>) -> Option<String> {
    let text = metadata?;
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let inviter = value.get("inviterId")?;
    if let Some(id) = inviter.as_str() {
        return Some(id.to_owned());
    }
    inviter.as_u64().map(|id| id.to_string())
}

/// Remove a suppressed inviter's attribution from a `member_join` metadata
/// blob, keeping every other key. A blob holding only the inviter becomes
/// `None` (no attribution), matching the blanked `inviter_id` in
/// invite snapshots. Blobs without that inviter return unchanged.
#[must_use]
pub fn scrubbed_member_join_metadata(metadata: Option<&str>, inviter: &str) -> Option<String> {
    let text = metadata?;
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    let hit = value.get("inviterId").is_some_and(|current| {
        current.as_str() == Some(inviter)
            || current.as_u64().is_some_and(|id| id.to_string() == inviter)
    });
    if !hit {
        return Some(text.to_owned());
    }
    value.as_object_mut()?.remove("inviterId");
    if value.as_object().is_some_and(|obj| obj.is_empty()) {
        None
    } else {
        Some(value.to_string())
    }
}

/// True when a per-user write for this pair must be dropped: the member is
/// suppressed, or the event's analytics family is disabled for the guild.
/// `None` members (anonymous counters) are never blocked.
pub async fn ingestion_blocked_in(
    connection: &mut PgConnection,
    guild_id: &str,
    member_id: Option<&str>,
    event_type: &str,
) -> Result<bool, sqlx::Error> {
    let Some(member_id) = member_id else {
        return Ok(false);
    };
    if suppressed_in(connection, guild_id, member_id).await? {
        return Ok(true);
    }
    category_disabled_in(connection, guild_id, event_type).await
}

/// [`ingestion_blocked_in`] over a pool for call sites with no open transaction.
pub async fn ingestion_blocked(
    pool: &Pool<Postgres>,
    guild_id: &str,
    member_id: Option<&str>,
    event_type: &str,
) -> Result<bool, sqlx::Error> {
    ingestion_blocked_in(&mut *pool.acquire().await?, guild_id, member_id, event_type).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inviter_attribution_extracts_and_scrubs() {
        assert_eq!(
            inviter_in_metadata(Some(r#"{"inviterId":"123"}"#)),
            Some("123".to_owned())
        );
        assert_eq!(
            inviter_in_metadata(Some(r#"{"inviterId":123}"#)),
            Some("123".to_owned())
        );
        assert_eq!(inviter_in_metadata(Some("{}")), None);
        assert_eq!(inviter_in_metadata(None), None);
        assert_eq!(inviter_in_metadata(Some("not json")), None);
        assert_eq!(
            scrubbed_member_join_metadata(Some(r#"{"inviterId":"123"}"#), "123"),
            None
        );
        let scrubbed =
            scrubbed_member_join_metadata(Some(r#"{"inviterId":"123","source":"x"}"#), "123")
                .expect("kept keys");
        assert!(!scrubbed.contains("inviterId"), "{scrubbed}");
        assert!(scrubbed.contains("\"source\":\"x\""), "{scrubbed}");
        let untouched = r#"{"inviterId":"999"}"#;
        assert_eq!(
            scrubbed_member_join_metadata(Some(untouched), "123"),
            Some(untouched.to_owned())
        );
    }
}
