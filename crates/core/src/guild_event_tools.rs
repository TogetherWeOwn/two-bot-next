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
