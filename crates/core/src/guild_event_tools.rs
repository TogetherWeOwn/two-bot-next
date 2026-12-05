use crate::commands::{
    CommandDefinition, CommandOption as OptionDef, CommandOptionType, PERM_MANAGE_EVENTS,
};

pub const COMMAND: &str = "event-tools";
pub const TEMPLATE_SLOTS: i64 = 20;
pub const LEAD_MIN: i64 = 5;
pub const LEAD_MAX: i64 = 120;

#[must_use]
pub fn command() -> CommandDefinition {
    use CommandOptionType::{Channel, Integer, String, SubCommand};
    let slot = OptionDef::new("slot", "Template slot", Integer)
        .int_range(1, TEMPLATE_SLOTS)
        .required();
    let sub = |name, description, options| {
        OptionDef::new(name, description, SubCommand).sub_options(options)
    };
    CommandDefinition::new(COMMAND, "Manage event templates and reminder timing")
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
                    OptionDef::new("at", "Start time with a UTC offset or Z", String)
                        .max_length(crate::scheduled::MAX_AT_CHARS as u32)
                        .required(),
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

#[cfg(feature = "db")]
pub mod templates {
    use serde::{Deserialize, Serialize};
    use sqlx::{types::Json, PgPool};

    use crate::event_reminder_store::HostEventWrite;

    #[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
    pub struct Template {
        pub title: String,
        pub description: Option<String>,
    }

    pub async fn save(
        write: &mut HostEventWrite<'_>,
        slot: i64,
        template: Template,
    ) -> Result<(), sqlx::Error> {
        let (guild, tx) = write.parts();
        sqlx::query("INSERT INTO guild_event_tools (guild_id, templates)
                     VALUES ($1, jsonb_build_object($2::text, $3::jsonb))
                     ON CONFLICT (guild_id) DO UPDATE SET templates = guild_event_tools.templates || EXCLUDED.templates, updated_at = now()")
            .bind(guild).bind(slot.to_string()).bind(Json(template)).execute(&mut **tx).await?;
        Ok(())
    }

    pub async fn load(
        pool: &PgPool,
        guild: &str,
        slot: i64,
    ) -> Result<Option<Template>, sqlx::Error> {
        let template: Option<Json<Template>> = sqlx::query_scalar(
            "SELECT templates -> $2::text FROM guild_event_tools WHERE guild_id = $1 AND templates ? $2::text",
        )
        .bind(guild)
        .bind(slot.to_string())
        .fetch_optional(pool)
        .await?;
        Ok(template.map(|Json(template)| template))
    }

    pub async fn delete(write: &mut HostEventWrite<'_>, slot: i64) -> Result<bool, sqlx::Error> {
        let (guild, tx) = write.parts();
        let result = sqlx::query(
            "UPDATE guild_event_tools SET templates = templates - $2::text, updated_at = now()
             WHERE guild_id = $1 AND templates ? $2::text",
        )
        .bind(guild)
        .bind(slot.to_string())
        .execute(&mut **tx)
        .await?;
        Ok(result.rows_affected() != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_host_permissions_and_event_option_limits() {
        let definition = command();
        assert_eq!(definition.name, "event-tools");
        assert_eq!(
            definition.default_member_permissions,
            Some(PERM_MANAGE_EVENTS.to_string())
        );
        let subcommands = definition.options;
        let names: Vec<_> = subcommands
            .iter()
            .map(|option| option.name.as_str())
            .collect();
        assert_eq!(names, ["save", "show", "delete", "schedule", "reminder"]);
        for subcommand in &subcommands {
            assert_eq!(subcommand.kind, CommandOptionType::SubCommand.as_u8());
        }
        for subcommand in &subcommands[..4] {
            let slot = &subcommand.options[0];
            assert_eq!(slot.name, "slot");
            assert_eq!(slot.kind, CommandOptionType::Integer.as_u8());
            assert_eq!(slot.required, Some(true));
            assert_eq!((slot.min_value, slot.max_value), (Some(1), Some(20)));
        }
        let save = &subcommands[0].options;
        assert_eq!(save[1].name, "title");
        assert_eq!(save[1].required, Some(true));
        assert_eq!(save[1].max_length, Some(100));
        assert_eq!(save[2].name, "description");
        assert_eq!(save[2].required, None);
        assert_eq!(save[2].max_length, Some(1000));

        let schedule = &subcommands[3].options;
        assert_eq!(schedule[1].name, "channel");
        assert_eq!(schedule[1].required, Some(true));
        assert_eq!(schedule[1].channel_types, [2]);
        assert_eq!(schedule[2].name, "at");
        assert_eq!(schedule[2].required, Some(true));
        assert_eq!(
            schedule[2].max_length,
            Some(crate::scheduled::MAX_AT_CHARS as u32)
        );
        let minutes = &subcommands[4].options[0];
        assert_eq!(minutes.name, "minutes");
        assert_eq!(minutes.required, None);
        assert_eq!((minutes.min_value, minutes.max_value), (Some(5), Some(120)));
    }
}
