//! Operator-only, paced reader for public guild message history.

use serde::Deserialize;
use sqlx::PgPool;
use thiserror::Error;
use twilight_model::{
    channel::{permission_overwrite::PermissionOverwriteType, Channel, ChannelType},
    guild::Permissions,
    id::{
        marker::{ChannelMarker, GuildMarker, MessageMarker, RoleMarker, UserMarker},
        Id,
    },
};

use crate::{
    backfill_metadata::{HistoricalMessage, HistoryChannel, HistoryError, MAX_AGE_DAYS},
    RestClient,
};

pub const MAX_PAGES_PER_RUN: usize = 20;
const EXCLUDED_KEYS: &[&str] = &[
    "DISCORD_STAFF_ALERT_CHANNEL_ID",
    "DISCORD_AUDIT_LOG_CHANNEL_ID",
    "DISCORD_MODERATION_LOG_CHANNEL_ID",
    "DISCORD_TICKET_CATEGORY_ID",
    "DISCORD_TICKET_PANEL_CHANNEL_ID",
];

#[derive(Debug, Error)]
pub enum BackfillError {
    #[error("channel is excluded or its public permissions could not be verified")]
    Ineligible,
    #[error("Discord history read refused or returned an invalid page")]
    Unreadable,
    #[error(transparent)]
    Storage(#[from] HistoryError),
}

#[derive(Deserialize)]
struct WireMessage {
    id: Id<MessageMarker>,
    channel_id: Id<ChannelMarker>,
    author: WireAuthor,
    webhook_id: Option<Id<UserMarker>>,
}

#[derive(Deserialize)]
struct WireAuthor {
    id: Id<UserMarker>,
    #[serde(default)]
    bot: bool,
}

#[derive(Deserialize)]
struct HistoryRole {
    id: Id<RoleMarker>,
    permissions: Permissions,
}

/// Returns whether the window is complete. A page cap leaves the committed
/// checkpoint available for the next invocation.
pub async fn run(
    pool: &PgPool,
    rest: &RestClient,
    scope: HistoryChannel,
    max_pages: usize,
) -> Result<bool, BackfillError> {
    let mut cursor = scope.cursor(pool).await?;
    let cutoff = time::OffsetDateTime::now_utc() - time::Duration::days(i64::from(MAX_AGE_DAYS));
    let cutoff_ms = cutoff.unix_timestamp_nanos() / 1_000_000;
    let past_window = |id: Id<MessageMarker>| {
        crate::snowflake_to_date_ms(&id.to_string()).is_some_and(|ms| i128::from(ms) < cutoff_ms)
    };
    if cursor.is_some_and(past_window) {
        return Ok(true);
    }
    prove_public(pool, rest, scope).await?;
    for _ in 0..max_pages.min(MAX_PAGES_PER_RUN) {
        let page: Vec<WireMessage> = rest
            .history_page(scope.channel, cursor)
            .await
            .map_err(|_| BackfillError::Unreadable)?
            .ok_or(BackfillError::Unreadable)?;
        if page.is_empty() {
            return Ok(true);
        }
        if page.iter().any(|row| row.channel_id != scope.channel) {
            return Err(BackfillError::Unreadable);
        }
        let messages: Vec<_> = page
            .into_iter()
            .map(|row| HistoricalMessage {
                id: row.id,
                author: (!row.author.bot && row.webhook_id.is_none()).then_some(row.author.id),
            })
            .collect();
        // Recheck after the GET before writing. This proof also precedes the
        // next GET, so the reader never knowingly continues after a scope change.
        prove_public(pool, rest, scope).await?;
        let next = scope.record_page(pool, cursor, &messages).await?;
        if past_window(next) {
            return Ok(true);
        }
        cursor = Some(next);
    }
    Ok(false)
}

async fn prove_public(
    pool: &PgPool,
    rest: &RestClient,
    scope: HistoryChannel,
) -> Result<(), BackfillError> {
    let channel = fetch_channel(rest, scope.channel).await?;
    if !matches!(
        channel.kind,
        ChannelType::GuildText | ChannelType::GuildAnnouncement
    ) {
        return Err(BackfillError::Ineligible);
    }
    let everyone = rest
        .history_roles::<Vec<HistoryRole>>(scope.guild)
        .await
        .ok()
        .flatten()
        .and_then(|roles| {
            roles
                .into_iter()
                .find(|role| role.id.get() == scope.guild.get())
        })
        .ok_or(BackfillError::Ineligible)?
        .permissions;
    if !channel_is_public(&channel, scope.guild, everyone) {
        return Err(BackfillError::Ineligible);
    }
    if let Some(id) = channel.parent_id {
        let parent = fetch_channel(rest, id).await?;
        if parent.kind != ChannelType::GuildCategory
            || !channel_is_public(&parent, scope.guild, everyone)
        {
            return Err(BackfillError::Ineligible);
        }
    }
    let target = channel.id.to_string();
    let parent = channel.parent_id.map(|id| id.to_string());
    let configured = EXCLUDED_KEYS.iter().any(|key| {
        std::env::var(key)
            .is_ok_and(|value| value.trim() == target || Some(value.trim()) == parent.as_deref())
    });
    let excluded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM public.tickets WHERE channel_id = $2)
          OR EXISTS (SELECT FROM public.guild_analytics_settings WHERE guild_id = $1 AND NOT activity_enabled)
          OR EXISTS (SELECT FROM public.guild_settings WHERE guild_id = $1 AND key = ANY($4)
                      AND btrim(value #>> '{}') IN ($2, $3))",
    )
    .bind(scope.guild.to_string())
    .bind(target)
    .bind(parent)
    .bind(EXCLUDED_KEYS)
    .fetch_one(pool)
    .await
    .map_err(HistoryError::from)?;
    if configured || excluded {
        return Err(BackfillError::Ineligible);
    }
    Ok(())
}

async fn fetch_channel(rest: &RestClient, id: Id<ChannelMarker>) -> Result<Channel, BackfillError> {
    rest.history_channel(id)
        .await
        .ok()
        .flatten()
        .filter(|channel| channel.id == id)
        .ok_or(BackfillError::Ineligible)
}

fn channel_is_public(channel: &Channel, guild: Id<GuildMarker>, mut everyone: Permissions) -> bool {
    let (Some(name), Some(overwrites)) = (&channel.name, &channel.permission_overwrites) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    if channel.guild_id != Some(guild)
        || channel.nsfw == Some(true)
        || name.is_empty()
        || crate::is_log_channel(&name, "")
        || ["staff", "ticket", "private", "moderator", "mod-", "admin"]
            .iter()
            .any(|word| name.contains(word))
        || channel
            .topic
            .as_deref()
            .is_some_and(|topic| topic.starts_with("two-ticket:"))
    {
        return false;
    }
    let public = Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY;
    for row in overwrites {
        if row.deny.intersects(public)
            || !matches!(
                row.kind,
                PermissionOverwriteType::Member | PermissionOverwriteType::Role
            )
        {
            return false;
        }
        if row.kind == PermissionOverwriteType::Role && row.id.get() == guild.get() {
            everyone.insert(row.allow);
        }
    }
    everyone.contains(public)
}
