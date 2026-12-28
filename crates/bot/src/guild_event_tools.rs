use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use twilight_model::{
    application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        Interaction, InteractionData,
    },
    channel::ChannelType,
    guild::Permissions,
};
use two_bot_core::{
    event_reminder_store::{
        begin_host_event_write, configured_lead_minutes, set_lead_minutes, HostEventWrite,
    },
    guild_event_tools::{templates, LEAD_MAX, LEAD_MIN, TEMPLATE_SLOTS},
    internal_actions::{EventInput, EventPlace},
    message_safety::neutralize_mentions,
    scheduled::{format_iso_ms, validate_schedule_at},
    scheduled_events::{ScheduledEvent, ScheduledEventMirror},
    self_roles::DISCORD_EPOCH_MS,
};
use two_bot_discord::{ActionExecutor, EventActionError, EventCall};

const INVALID: &str = "Check the command options and try again.";
const EMPTY: &str = "There is no template in that slot.";
const UNCONFIRMED: &str =
    "Discord did not confirm the event. Check Discord Events before trying again.";

pub(crate) async fn execute(
    guild_id: u64,
    pool: &PgPool,
    rest: &ActionExecutor,
    interaction: &Interaction,
    now: u64,
) -> Result<String, &'static str> {
    use CommandOptionValue::{Channel, Integer, String as Text, SubCommand};
    if interaction.guild_id.map(|id| id.get()) != Some(guild_id) {
        return Err("Event tools are only available in this server.");
    }
    let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
        return Err(INVALID);
    };
    let [CommandDataOption {
        name,
        value: SubCommand(options),
    }] = data.options.as_slice()
    else {
        return Err(INVALID);
    };
    if options.len() > 3
        || options.iter().enumerate().any(|(index, option)| {
            options[..index]
                .iter()
                .any(|prior| prior.name == option.name)
        })
    {
        return Err(INVALID);
    }
    let get = |name| {
        options
            .iter()
            .find(|option| option.name == name)
            .map(|option| &option.value)
    };
    let guild = guild_id.to_string();
    if name == "reminder" {
        let minutes = match get("minutes") {
            Some(Integer(value)) if (LEAD_MIN..=LEAD_MAX).contains(value) => {
                let mut tx = host_write(pool, &guild, interaction).await?;
                set_lead_minutes(&mut tx, *value as i16)
                    .await
                    .map_err(store_error)?;
                tx.commit().await.map_err(store_error)?;
                *value as i16
            }
            None => configured_lead_minutes(pool, &guild)
                .await
                .map_err(store_error)?,
            _ => return Err(INVALID),
        };
        return Ok(format!(
            "Reminders start {minutes} minutes before each event."
        ));
    }
    let Some(Integer(slot)) = get("slot") else {
        return Err(INVALID);
    };
    if !(1..=TEMPLATE_SLOTS).contains(slot) {
        return Err(INVALID);
    }
    if name == "save" {
        let title = clean_text(get("title").ok_or(INVALID)?, 100)?;
        let description = get("description")
            .map(|value| clean_text(value, 1000))
            .transpose()?;
        let template = templates::Template { title, description };
        let mut tx = host_write(pool, &guild, interaction).await?;
        templates::save(&mut tx, *slot, template)
            .await
            .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        return Ok(format!("Saved template in slot {slot}."));
    }
    if name == "delete" {
        let mut tx = host_write(pool, &guild, interaction).await?;
        let removed = templates::delete(&mut tx, *slot)
            .await
            .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        return removed
            .then(|| format!("Deleted template in slot {slot}."))
            .ok_or(EMPTY);
    }
    let templates::Template { title, description } = templates::load(pool, &guild, *slot)
        .await
        .map_err(store_error)?
        .ok_or(EMPTY)?;
    if !valid_text(&title, 100)
        || description
            .as_deref()
            .is_some_and(|text| !valid_text(text, 1000))
    {
        return Err("The saved template is invalid.");
    }
    if name == "show" {
        return Ok(match description {
            Some(description) => format!("{title}\n{description}"),
            None => title,
        });
    }
    let ("schedule", Some(Channel(id)), Some(Text(at))) =
        (name.as_str(), get("channel"), get("at"))
    else {
        return Err(INVALID);
    };
    let required = Permissions::VIEW_CHANNEL | Permissions::CONNECT | Permissions::CREATE_EVENTS;
    let can_create = data
        .resolved
        .as_ref()
        .and_then(|resolved| resolved.channels.get(id))
        .is_some_and(|channel| {
            channel.id == *id
                && channel.kind == ChannelType::GuildVoice
                && (channel.permissions.contains(Permissions::ADMINISTRATOR)
                    || channel.permissions.contains(required))
        });
    if !can_create {
        return Err("Choose a voice channel where you can create events.");
    }
    let starts = validate_schedule_at(at, now)
        .map_err(|_| "Enter a future start time with a UTC offset or Z.")?;
    let channel = id.to_string();
    let input = EventInput {
        name: title,
        description,
        starts_at: format_iso_ms(starts),
        ends_at: format_iso_ms(starts + 3_600_000),
        place: EventPlace::Channel(channel.clone()),
    };
    schedule_event(pool, rest, &guild, interaction, channel, input).await
}

async fn host_write<'guild>(
    pool: &PgPool,
    guild: &'guild str,
    interaction: &Interaction,
) -> Result<HostEventWrite<'guild>, &'static str> {
    let member = interaction.author_id().ok_or(INVALID)?.to_string();
    let created_ms = ((interaction.id.get() >> 22) + DISCORD_EPOCH_MS) as i64;
    begin_host_event_write(pool, guild, &member, created_ms)
        .await
        .map_err(store_error)?
        .ok_or("Event tools could not verify your current server membership. Try again shortly.")
}

struct HostEventMirror<'a> {
    pool: &'a PgPool,
    interaction: &'a Interaction,
    accepted: OnceLock<String>,
}

impl ScheduledEventMirror for HostEventMirror<'_> {
    async fn upsert(
        &self,
        guild: &str,
        observed_at: &str,
        event: &ScheduledEvent,
    ) -> Result<(), String> {
        let _ = self.accepted.set(event.id.clone());
        let mut tx = host_write(self.pool, guild, self.interaction).await?;
        two_bot_core::website_store::upsert_host_event(&mut tx, observed_at, event)
            .await
            .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        Ok(())
    }
}

async fn schedule_event(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    interaction: &Interaction,
    channel: String,
    input: EventInput,
) -> Result<String, &'static str> {
    let fingerprint = serde_json::json!([channel, input.starts_at, input.name, input.description]);
    let digest = hex::encode(Sha256::digest(fingerprint.to_string()));
    let attempt = format!("event:host_schedule:{guild}:{digest}");
    let scheduled =
        |event: &str| format!("Scheduled your event. https://discord.com/events/{guild}/{event}");
    let mut tx = host_write(pool, guild, interaction).await?;
    // Keep the fence after an uncertain create. A fresh interaction that
    // requests the same event must check Discord instead of sending again.
    sqlx::query(
        "DELETE FROM automation_audit_log WHERE guild_id = $1 AND action = 'event_tools.schedule'
         AND created_at < clock_timestamp() - interval '366 days'",
    )
    .bind(guild)
    .execute(tx.scheduling_connection())
    .await
    .map_err(store_error)?;
    let claim: Option<String> = sqlx::query_scalar(
        "INSERT INTO automation_audit_log (id, guild_id, action, outcome, created_at)
         SELECT $1, $2, 'event_tools.schedule', 'unknown', clock_timestamp()
         WHERE (SELECT count(*) FROM automation_audit_log
                WHERE guild_id = $2 AND action = 'event_tools.schedule') < 10000
         ON CONFLICT (id) DO NOTHING
         RETURNING created_at::text",
    )
    .bind(&attempt)
    .bind(guild)
    .fetch_optional(tx.scheduling_connection())
    .await
    .map_err(store_error)?;
    let claim = if let Some(claim) = claim {
        tx.commit().await.map_err(store_error)?;
        claim
    } else {
        let event: Option<Option<String>> =
            sqlx::query_scalar("SELECT target_key FROM automation_audit_log WHERE id = $1")
                .bind(&attempt)
                .fetch_optional(tx.scheduling_connection())
                .await
                .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        let event = match event {
            Some(Some(event)) => event,
            Some(None) => return Err(UNCONFIRMED),
            None => return Err("This server has reached the event scheduling limit."),
        };
        match still_scheduled(rest, guild, &event, &input.starts_at).await {
            Some(true) => return Ok(scheduled(&event)),
            Some(false) => replace_receipt(pool, guild, interaction, &attempt, &event).await?,
            None => return Err(UNCONFIRMED),
        }
    };
    let call = EventCall::Upsert {
        event_id: None,
        input,
    };
    let mirror = HostEventMirror {
        pool,
        interaction,
        accepted: OnceLock::new(),
    };
    if let Err(error) = rest
        .execute_event(guild, &call, &mirror, two_bot_core::funnel::now_iso)
        .await
    {
        two_bot_core::interaction_scope::record_failure("guild_event_create");
        if matches!(&error, EventActionError::Discord(cause) if cause.proves_no_effect())
            || error.is_admission_blocked()
            || error.is_admission_storage()
        {
            sqlx::query("DELETE FROM automation_audit_log WHERE id = $1 AND created_at = $2::text::timestamptz")
                .bind(&attempt)
                .bind(&claim)
                .execute(pool)
                .await
                .map_err(store_error)?;
            return Err("Event creation was refused. Try again shortly.");
        }
    }
    let event = mirror.accepted.get().ok_or(UNCONFIRMED)?;
    if let Err(error) = sqlx::query(
        "UPDATE automation_audit_log SET target_key = $2, outcome = 'succeeded'
         WHERE id = $1 AND created_at = $3::text::timestamptz",
    )
    .bind(&attempt)
    .bind(event)
    .bind(&claim)
    .execute(pool)
    .await
    {
        store_error(error);
    }
    Ok(scheduled(event))
}

/// Whether the event in a receipt still runs at the requested time. `None` when Discord did
/// not give a clear answer.
async fn still_scheduled(
    rest: &ActionExecutor,
    guild: &str,
    event: &str,
    starts_at: &str,
) -> Option<bool> {
    let Some(live) = rest.get_scheduled_event(guild, event).await.ok()? else {
        return Some(false);
    };
    let start = |at: &str| OffsetDateTime::parse(at, &Rfc3339).ok();
    match live["status"].as_u64()? {
        1 => Some(start(live["scheduled_start_time"].as_str()?)? == start(starts_at)?),
        2 => Some(true),
        3 | 4 => Some(false),
        _ => None,
    }
}

/// Take over the receipt of an event that is gone, so this request can create the event
/// again. Only one of several requests gets it.
async fn replace_receipt(
    pool: &PgPool,
    guild: &str,
    interaction: &Interaction,
    attempt: &str,
    gone: &str,
) -> Result<String, &'static str> {
    let mut tx = host_write(pool, guild, interaction).await?;
    let claim: Option<String> = sqlx::query_scalar(
        "UPDATE automation_audit_log
         SET target_key = NULL, outcome = 'unknown', created_at = clock_timestamp()
         WHERE id = $1 AND target_key = $2
         RETURNING created_at::text",
    )
    .bind(attempt)
    .bind(gone)
    .fetch_optional(tx.scheduling_connection())
    .await
    .map_err(store_error)?;
    tx.commit().await.map_err(store_error)?;
    claim.ok_or(UNCONFIRMED)
}

fn clean_text(value: &CommandOptionValue, max: usize) -> Result<String, &'static str> {
    let CommandOptionValue::String(raw) = value else {
        return Err(INVALID);
    };
    if raw.len() > max * 4 {
        return Err(INVALID);
    }
    let text = neutralize_mentions(raw.trim());
    valid_text(&text, max).then_some(text).ok_or(INVALID)
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.encode_utf16().count() <= max
        && !text.chars().any(|ch| ch.is_control() && ch != '\n')
}

fn store_error(error: sqlx::Error) -> &'static str {
    two_bot_core::interaction_scope::record_failure("guild_event_tools_store");
    tracing::warn!(
        reason = crate::db_log::db_class(&error),
        "Event tools store failed"
    );
    "Event tools could not read or save your settings. Try again shortly."
}
