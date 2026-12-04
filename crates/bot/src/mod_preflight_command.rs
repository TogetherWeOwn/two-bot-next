//! Private, read-only snapshot of four bot permissions in the invoking channel.

use std::time::Duration;

use tokio::time::{timeout_at, Instant};
use twilight_model::{
    application::interaction::{Interaction, InteractionData},
    channel::{ChannelFlags, ChannelType},
    guild::Permissions,
};
use two_bot_core::RouterRefusal;
use two_bot_discord::ActionExecutor;

use super::warning_history_authorizer::{
    actor_can_use_channel, channel_bits, read, read_authorities, Refusal,
};

const UNAVAILABLE: &str =
    "Could not verify the bot's permissions in this channel. Please try again shortly.";

/// The shared command runtime has already verified the application and home
/// guild and acknowledged privately. Only gateway IDs can select the channel.
pub(crate) async fn reply(executor: &ActionExecutor, interaction: &Interaction) -> String {
    let (
        Some(InteractionData::ApplicationCommand(command)),
        Some(guild),
        Some(channel),
        Some(actor),
    ) = (
        interaction.data.as_ref(),
        interaction.guild_id,
        interaction.channel.as_ref(),
        interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref()),
    )
    else {
        return UNAVAILABLE.to_owned();
    };
    if command.guild_id != Some(guild)
        || !command.options.is_empty()
        || actor.bot
        || channel.guild_id.is_some_and(|id| id != guild)
        || !matches!(
            channel.kind,
            ChannelType::GuildText | ChannelType::GuildAnnouncement
        )
    {
        return "Run /mod-preflight with no options in a server text or announcement channel."
            .to_owned();
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let result = timeout_at(deadline, async {
        let guild = guild.to_string();
        let actor = actor.id.to_string();
        let channel_type = u64::from(u8::from(channel.kind));
        let channel = channel.id.to_string();
        let (facts, actor, bot) = read_authorities(executor, &guild, &actor, deadline).await?;
        let doc = read(executor, &format!("/channels/{channel}"), deadline).await?;
        if doc.get("flags").is_some_and(|flags| {
            flags
                .as_u64()
                .is_none_or(|bits| bits & ChannelFlags::CHANNEL_OBFUSCATED.bits() != 0)
        }) {
            return Err(Refusal::Unavailable);
        }
        let (actor_bits, bot_bits) =
            channel_bits(&doc, &channel, &facts, &actor, &bot, channel_type)?;
        if !actor_can_use_channel(actor_bits) {
            return Err(Refusal::Denied);
        }
        Ok(bot_bits)
    })
    .await;
    match result {
        Ok(Ok(bits)) if Instant::now() < deadline => render(bits),
        Ok(Err(Refusal::Denied)) => RouterRefusal::ModPreflightPermission.message(),
        _ => UNAVAILABLE.to_owned(),
    }
}

fn render(bits: Permissions) -> String {
    // Discord implicitly denies other channel permissions without View Channel.
    let yes_no = |permission| {
        if bits.contains(Permissions::VIEW_CHANNEL | permission) {
            "Yes"
        } else {
            "No"
        }
    };
    format!(
        "Bot permissions in this channel\nView Channel — {}\nRead Message History — {}\nManage Messages — {}\nManage Channels — {}",
        yes_no(Permissions::VIEW_CHANNEL),
        yes_no(Permissions::READ_MESSAGE_HISTORY),
        yes_no(Permissions::MANAGE_MESSAGES),
        yes_no(Permissions::MANAGE_CHANNELS),
    )
}
