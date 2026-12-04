//! Read-only discovery, separate from LFG mutation, delivery and audit paths.

use twilight_model::{
    application::interaction::Interaction, channel::ChannelType, guild::Permissions,
};
use two_bot_core::{lfg_list, lfg_list::ListCursor, lfg_store};

/// Discord supplies the member's effective permissions in the invocation
/// channel, including overwrites. A jump link needs both view and history.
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
    cursor: Option<&str>,
    command: &str,
) -> Result<String, &'static str> {
    let after = match cursor {
        Some(token) => {
            Some(ListCursor::decode(token, guild, channel).ok_or(lfg_list::INVALID_PAGE)?)
        }
        None => None,
    };
    let posts = lfg_store::list_lfg_channel(pool, guild, channel, after.as_ref())
        .await
        .map_err(|_| lfg_list::UNAVAILABLE)?;
    lfg_list::render_page_for(
        command,
        guild,
        channel,
        &posts,
        after.is_some(),
        time::OffsetDateTime::now_utc().unix_timestamp(),
    )
}
