use sqlx::{PgExecutor, PgPool};

use crate::commands::{
    CommandDefinition, CommandOption as OptionDef, CommandOptionType, PERM_MANAGE_EVENTS,
};

pub const COMMAND: &str = "event-tools";
pub const TEMPLATE_SLOTS: i64 = 20;
pub const LEAD_MIN: i64 = 5;
pub const LEAD_MAX: i64 = 120;
pub const DEFAULT_LEAD: i16 = 15;

#[must_use]
pub fn command() -> CommandDefinition {
    use CommandOptionType::{Channel, Integer, String, SubCommand};
    let slot = OptionDef::new("slot", "Template slot", Integer)
        .int_range(1, TEMPLATE_SLOTS)
        .required();
    let sub = |name, description, options| {
        OptionDef::new(name, description, SubCommand).sub_options(options)
    };
    CommandDefinition::new(COMMAND, "Manage Guild Plus event templates and reminders")
        .permissions(PERM_MANAGE_EVENTS)
        .options(vec![
            sub(
                "save",
                "Save or replace a template",
                vec![
                    slot.clone(),
                    OptionDef::new("title", "Event title", String)
                        .max_length(100)
                        .required(),
                    OptionDef::new("description", "Event description", String).max_length(1000),
                ],
            ),
            sub("show", "Show a template", vec![slot.clone()]),
            sub("delete", "Delete a template", vec![slot.clone()]),
            sub(
                "schedule",
                "Schedule a one-hour event from a template",
                vec![
                    slot,
                    OptionDef::new("channel", "Event voice channel", Channel)
                        .channel_types(vec![2])
                        .required(),
                    OptionDef::new("at", "Start time with a UTC offset or Z", String).required(),
                ],
            ),
            sub(
                "reminder",
                "Show or set this server's reminder lead time",
                vec![
                    OptionDef::new("minutes", "Minutes before the event starts", Integer)
                        .int_range(LEAD_MIN, LEAD_MAX),
                ],
            ),
        ])
}

pub async fn lead_minutes<'e>(
    executor: impl PgExecutor<'e>,
    guild: &str,
) -> Result<i16, sqlx::Error> {
    let lead = sqlx::query_scalar("SELECT lead_minutes FROM guild_event_tools WHERE guild_id = $1")
        .bind(guild)
        .fetch_optional(executor)
        .await?;
    Ok(lead.unwrap_or(DEFAULT_LEAD))
}

pub async fn set_lead_minutes(pool: &PgPool, guild: &str, lead: i16) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    crate::event_reminder_store::lock_guild(&mut tx, guild).await?;
    sqlx::query("INSERT INTO guild_event_tools (guild_id, lead_minutes) VALUES ($1, $2)
                 ON CONFLICT (guild_id) DO UPDATE SET lead_minutes = EXCLUDED.lead_minutes, updated_at = now()")
        .bind(guild).bind(lead).execute(&mut *tx).await?;
    tx.commit().await
}
