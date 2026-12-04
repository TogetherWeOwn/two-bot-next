//! Private discovery of native Discord events from the live mirror.

use std::time::Duration;

use serde_json::Value;
use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use twilight_model::application::{
    command::CommandType,
    interaction::{Interaction, InteractionData},
};
use two_bot_discord::{onboarding_permissions::MemberAccess, ActionExecutor};

const EMPTY: &str = "I couldn't find an upcoming event you can open.";

struct Candidate {
    id: u64,
    start: OffsetDateTime,
    channel: Option<(u64, u64)>,
}

pub(super) async fn reply(
    pool: &PgPool,
    executor: &ActionExecutor,
    interaction: &Interaction,
) -> String {
    let event = tokio::time::timeout(
        Duration::from_secs(15),
        next_event(pool, executor, interaction),
    )
    .await
    .ok()
    .flatten();
    match event {
        Some((guild, event)) => {
            format!("Open the next event: <https://discord.com/events/{guild}/{event}>")
        }
        None => EMPTY.to_owned(),
    }
}

async fn next_event(
    pool: &PgPool,
    executor: &ActionExecutor,
    interaction: &Interaction,
) -> Option<(u64, u64)> {
    let guild_id = interaction.guild_id?.get();
    let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
        return None;
    };
    if data.kind != CommandType::ChatInput
        || data.guild_id != interaction.guild_id
        || !data.options.is_empty()
    {
        return None;
    }
    let member = interaction.member.as_ref()?.user.as_ref()?;
    if member.bot {
        return None;
    }
    let guild = guild_id.to_string();
    // Both mirror writers store UTC ISO strings with millisecond precision.
    // The existing (guild_id, starts_at) index supports this ordered read.
    let ids = sqlx::query_scalar::<_, String>(
        "SELECT event_id FROM scheduled_events
         WHERE guild_id = $1 AND status = 'scheduled' AND starts_at > $2
         ORDER BY starts_at, event_id LIMIT 5",
    )
    .bind(&guild)
    .bind(two_bot_core::now_iso())
    .fetch_all(pool)
    .await
    .inspect_err(|_| tracing::warn!("next-event mirror read failed"))
    .ok()?;

    let mut candidates = Vec::new();
    for id in ids {
        let Ok(id) = two_bot_core::rsvp::validate_event_id(&id) else {
            continue;
        };
        let Ok(Some(event)) = executor.get_scheduled_event(&guild, &id).await else {
            continue;
        };
        if let Some(candidate) = live_candidate(&event, &guild, &id) {
            candidates.push(candidate);
        }
    }
    if candidates.is_empty() {
        return None;
    }
    // The live start may have changed since the mirror was refreshed.
    candidates.sort_unstable_by_key(|candidate| (candidate.start, candidate.id));
    let access = MemberAccess::load(executor, guild_id, member.id.get())
        .await
        .ok()??;
    for Candidate { id, start, channel } in candidates {
        let permitted = match channel {
            None => true, // A guild-only external event needs current guild membership.
            Some((channel_id, kind)) => access
                .permits_event_channel(executor, channel_id, kind)
                .await
                .unwrap_or(false),
        };
        if permitted && start > OffsetDateTime::now_utc() {
            return Some((guild_id, id));
        }
    }
    None
}

fn live_candidate(event: &Value, guild: &str, id: &str) -> Option<Candidate> {
    if event["id"].as_str() != Some(id)
        || event["guild_id"].as_str() != Some(guild)
        || event["status"].as_u64() != Some(1)
        || event["privacy_level"].as_u64() != Some(2)
    {
        return None;
    }
    let start = OffsetDateTime::parse(event["scheduled_start_time"].as_str()?, &Rfc3339).ok()?;
    if start <= OffsetDateTime::now_utc() {
        return None;
    }
    let channel = match (event["entity_type"].as_u64()?, event.get("channel_id")) {
        (kind @ (1 | 2), Some(Value::String(channel_id))) => {
            let channel_id = channel_id.parse().ok().filter(|id| *id != 0)?;
            Some((channel_id, if kind == 1 { 13 } else { 2 }))
        }
        (3, None | Some(Value::Null)) => None,
        _ => return None,
    };
    Some(Candidate {
        id: id.parse().ok()?,
        start,
        channel,
    })
}
