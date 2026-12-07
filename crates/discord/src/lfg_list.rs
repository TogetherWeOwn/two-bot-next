//! Read-only discovery, separate from LFG mutation, delivery and audit paths.

use twilight_model::{
    application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        Interaction,
    },
    channel::ChannelType,
    guild::Permissions,
};
use two_bot_core::{
    lfg_list::{self, ListCursor, INVALID_PAGE, PILOT_COMMAND, UPCOMING_OPTION},
    lfg_store,
};

pub(crate) fn pilot_channel(expected: u64, interaction: &Interaction) -> Option<String> {
    let channel = interaction.channel.as_ref()?;
    let permissions = interaction.member.as_ref()?.permissions?;
    (channel.id.get() == expected
        && channel.kind == ChannelType::GuildText
        && permissions.contains(Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY))
    .then(|| channel.id.to_string())
}

pub(crate) async fn list(
    pool: &sqlx::PgPool,
    guild: &str,
    channel: &str,
    options: &[CommandDataOption],
    command: &str,
) -> Result<String, &'static str> {
    let pilot = command == PILOT_COMMAND;
    let mut after = None;
    let mut requested_upcoming = None;
    for option in options {
        match (option.name.as_str(), &option.value) {
            ("cursor", CommandOptionValue::String(token)) if after.is_none() => {
                after = Some(ListCursor::decode(token, guild, channel).ok_or(INVALID_PAGE)?);
            }
            (UPCOMING_OPTION, CommandOptionValue::Boolean(value))
                if pilot && requested_upcoming.is_none() =>
            {
                requested_upcoming = Some(*value);
            }
            _ => return Err(INVALID_PAGE),
        }
    }
    let upcoming = after.as_ref().map_or_else(
        || requested_upcoming.unwrap_or(false),
        |cursor| cursor.upcoming,
    );
    if (upcoming && !pilot) || requested_upcoming.is_some_and(|requested| requested != upcoming) {
        return Err(INVALID_PAGE);
    }

    let now = time::OffsetDateTime::now_utc();
    let posts = lfg_store::list_lfg_channel(
        pool,
        guild,
        channel,
        after.as_ref(),
        upcoming.then_some(now),
    )
    .await
    .map_err(|_| lfg_list::UNAVAILABLE)?;
    lfg_list::render_page_for(
        command,
        guild,
        channel,
        &posts,
        after.is_some(),
        now.unix_timestamp(),
        upcoming,
    )
}
