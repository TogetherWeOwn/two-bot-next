use sqlx::{PgPool, Postgres, Transaction};
use twilight_model::application::interaction::{
    application_command::{CommandDataOption, CommandOptionValue},
    Interaction, InteractionData,
};
use two_bot_core::{
    event_reminder_store::{begin_host_event_write, configured_lead_minutes, set_lead_minutes},
    guild_event_tools::{templates, LEAD_MAX, LEAD_MIN, TEMPLATE_SLOTS},
    message_safety::neutralize_mentions,
    self_roles::DISCORD_EPOCH_MS,
};

const INVALID: &str = "Check the command options and try again.";
const EMPTY: &str = "There is no template in that slot.";

pub(crate) async fn execute(
    guild_id: u64,
    pool: &PgPool,
    interaction: &Interaction,
) -> Result<String, &'static str> {
    use CommandOptionValue::{Integer, SubCommand};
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
                set_lead_minutes(&mut tx, &guild, *value as i16)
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
        templates::save(&mut *tx, &guild, *slot, template)
            .await
            .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        return Ok(format!("Saved template in slot {slot}."));
    }
    if name == "delete" {
        let mut tx = host_write(pool, &guild, interaction).await?;
        let removed = templates::delete(&mut *tx, &guild, *slot)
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
    Err(INVALID)
}

async fn host_write(
    pool: &PgPool,
    guild: &str,
    interaction: &Interaction,
) -> Result<Transaction<'static, Postgres>, &'static str> {
    let member = interaction.author_id().ok_or(INVALID)?.to_string();
    let created_ms = ((interaction.id.get() >> 22) + DISCORD_EPOCH_MS) as i64;
    begin_host_event_write(pool, guild, &member, created_ms)
        .await
        .map_err(store_error)?
        .ok_or("Event tools could not verify your current server membership. Try again shortly.")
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
