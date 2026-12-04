use sqlx::PgPool;
use twilight_model::{
    application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        Interaction, InteractionData,
    },
    channel::ChannelType,
    guild::Permissions,
};
use two_bot_core::{
    event_reminder_store::{configured_lead_minutes, set_lead_minutes},
    guild_event_tools::{templates, LEAD_MAX, LEAD_MIN, TEMPLATE_SLOTS},
    internal_actions::{EventInput, EventPlace},
    message_safety::neutralize_mentions,
    scheduled::{format_iso_ms, validate_schedule_at},
};
use two_bot_discord::{internal_events::EventCall, ActionExecutor};

const INVALID: &str = "Check the command options and try again.";
const EMPTY: &str = "There is no template in that slot.";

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
                set_lead_minutes(pool, &guild, *value as i16)
                    .await
                    .map_err(store_error)?;
                *value as i16
            }
            None => configured_lead_minutes(pool, &guild)
                .await
                .map_err(store_error)?,
            _ => return Err(INVALID),
        };
        return Ok(format!(
            "This server's reminders start {minutes} minutes before each event."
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
        templates::save(pool, &guild, *slot, template)
            .await
            .map_err(store_error)?;
        return Ok(format!("Saved template in slot {slot}."));
    }
    if name == "delete" {
        let removed = templates::delete(pool, &guild, *slot)
            .await
            .map_err(store_error)?;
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
    let input = EventInput {
        name: title,
        description,
        starts_at: format_iso_ms(starts),
        ends_at: format_iso_ms(starts + 3_600_000),
        place: EventPlace::Channel(id.to_string()),
    };
    let call = EventCall::Upsert {
        event_id: None,
        input,
    };
    let receipt = rest
        .execute_event(&guild, &call, pool, two_bot_core::funnel::now_iso)
        .await
        .map_err(|_| {
            two_bot_core::interaction_scope::record_failure("guild_event_create");
            "Discord did not confirm the event. Check Discord Events before trying again."
        })?;
    let event = receipt["event_id"]
        .as_str()
        .ok_or("Check Discord Events for the result.")?;
    Ok(format!(
        "Scheduled your event. https://discord.com/events/{guild}/{event}"
    ))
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
