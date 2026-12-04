use serde_json::{json, Value};
use sqlx::PgPool;
use twilight_model::{
    application::interaction::{
        application_command::CommandOptionValue, Interaction, InteractionData,
    },
    channel::ChannelType,
    guild::Permissions,
};
use two_bot_core::{
    event_reminder_store::{configured_lead_minutes, set_lead_minutes},
    guild_event_tools::{LEAD_MAX, LEAD_MIN, TEMPLATE_SLOTS},
    internal_actions::{EventInput, EventPlace},
    message_safety::neutralize_mentions,
    scheduled::{format_iso_ms, validate_schedule_at},
};
use two_bot_discord::{internal_events::EventCall, ActionExecutor};

const INVALID: &str = "Check the command options and try again.";
const EMPTY: &str = "There is no template in that slot.";

pub(crate) struct Pilot {
    guild: u64,
    entitled: Box<dyn Fn(u64) -> bool + Send + Sync>,
}

impl Pilot {
    pub(crate) fn new(
        flag: Option<&str>,
        guild: u64,
        entitled: impl Fn(u64) -> bool + Send + Sync + 'static,
    ) -> Option<Self> {
        (flag == Some("1") && guild != 0).then(|| Self {
            guild,
            entitled: Box::new(entitled),
        })
    }

    pub(crate) fn entitled(&self, guild: u64) -> bool {
        guild == self.guild && (self.entitled)(guild)
    }

    pub(crate) fn allows(&self, interaction: &Interaction) -> bool {
        interaction
            .guild_id
            .is_some_and(|guild| self.entitled(guild.get()))
            && interaction
                .member
                .as_ref()
                .and_then(|member| member.permissions)
                .is_some_and(|permissions| {
                    permissions.intersects(Permissions::MANAGE_EVENTS | Permissions::ADMINISTRATOR)
                })
    }

    pub(crate) async fn execute(
        &self,
        pool: &PgPool,
        rest: &ActionExecutor,
        interaction: &Interaction,
        now: u64,
    ) -> Result<String, &'static str> {
        if !self.allows(interaction) {
            return Err("Guild Plus event tools are unavailable.");
        }
        let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
            return Err(INVALID);
        };
        let [branch] = data.options.as_slice() else {
            return Err(INVALID);
        };
        let CommandOptionValue::SubCommand(options) = &branch.value else {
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
        let guild = self.guild.to_string();
        if branch.name == "reminder" {
            let minutes = match get("minutes") {
                Some(CommandOptionValue::Integer(value))
                    if (LEAD_MIN..=LEAD_MAX).contains(value) =>
                {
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
        let Some(CommandOptionValue::Integer(slot)) = get("slot") else {
            return Err(INVALID);
        };
        if !(1..=TEMPLATE_SLOTS).contains(slot) {
            return Err(INVALID);
        }
        let key = slot.to_string();
        if branch.name == "save" {
            let title = clean_text(get("title").ok_or(INVALID)?, 100)?;
            let description = get("description")
                .map(|value| clean_text(value, 1000))
                .transpose()?;
            sqlx::query("INSERT INTO guild_event_tools (guild_id, templates)
                         VALUES ($1, jsonb_build_object($2::text, $3::jsonb))
                         ON CONFLICT (guild_id) DO UPDATE SET templates = guild_event_tools.templates || EXCLUDED.templates, updated_at = now()")
                .bind(&guild).bind(&key).bind(json!({"title": title, "description": description}))
                .execute(pool).await.map_err(store_error)?;
            return Ok(format!("Saved template in slot {slot}."));
        }
        if branch.name == "delete" {
            let removed = sqlx::query(
                "UPDATE guild_event_tools SET templates = templates - $2::text, updated_at = now()
                                       WHERE guild_id = $1 AND templates ? $2::text",
            )
            .bind(&guild)
            .bind(&key)
            .execute(pool)
            .await
            .map_err(store_error)?;
            return if removed.rows_affected() == 0 {
                Err(EMPTY)
            } else {
                Ok(format!("Deleted template in slot {slot}."))
            };
        }
        let template: Option<Value> = sqlx::query_scalar(
            "SELECT templates -> $2::text FROM guild_event_tools WHERE guild_id = $1 AND templates ? $2::text",
        ).bind(&guild).bind(&key).fetch_optional(pool).await.map_err(store_error)?;
        let template = template.ok_or(EMPTY)?;
        let title = template["title"]
            .as_str()
            .ok_or("The saved template is invalid.")?;
        let description = template["description"].as_str();
        if !valid_text(title, 100) || description.is_some_and(|text| !valid_text(text, 1000)) {
            return Err("The saved template is invalid.");
        }
        if branch.name == "show" {
            return Ok(format!("{title}\n{}", description.unwrap_or_default()));
        }
        let (Some(CommandOptionValue::Channel(id)), Some(CommandOptionValue::String(at))) =
            (get("channel"), get("at"))
        else {
            return Err(INVALID);
        };
        if branch.name != "schedule"
            || !data
                .resolved
                .as_ref()
                .and_then(|resolved| resolved.channels.get(id))
                .is_some_and(|channel| {
                    channel.id == *id
                        && channel.kind == ChannelType::GuildVoice
                        && (channel.permissions.contains(Permissions::ADMINISTRATOR)
                            || channel.permissions.contains(
                                Permissions::VIEW_CHANNEL
                                    | Permissions::CONNECT
                                    | Permissions::CREATE_EVENTS,
                            ))
                })
        {
            return Err("Choose a voice channel where you can create events.");
        }
        let starts = validate_schedule_at(at, now)
            .map_err(|_| "Enter a future start time with a UTC offset or Z.")?;
        if !self.entitled(self.guild) {
            return Err("Guild Plus event tools are unavailable.");
        }
        // Discord accepts an interaction's deferred response once, so a replay
        // cannot reach this mutation through the slash runtime.
        let input = EventInput {
            name: title.to_owned(),
            description: description.map(str::to_owned),
            starts_at: format_iso_ms(starts),
            ends_at: format_iso_ms(starts + 3_600_000),
            place: EventPlace::Channel(id.to_string()),
        };
        let receipt = rest
            .execute_event(
                &guild,
                &EventCall::Upsert {
                    event_id: None,
                    input,
                },
                pool,
                two_bot_core::funnel::now_iso,
            )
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
        "Guild Plus event tools store failed"
    );
    "Event tools could not read or save your settings. Try again shortly."
}
