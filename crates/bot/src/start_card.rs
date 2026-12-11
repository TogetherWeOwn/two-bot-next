//! Generated quick-start card for the start channel.
//!
//! One message listing the member commands the bot actually published. It is
//! built from the confirmed publication snapshot (never a hand-written list),
//! posted once and then edited in place, so a publish costs at most one edit
//! and a repeat publish with the same registry costs none. Off by default:
//! `TWO_START_CARD_CHANNEL_ID` unset (or invalid) turns the whole path off, and
//! a live identity that is not cleared for announcements is refused.

use std::collections::HashSet;

use two_bot_core::{
    activation::{evaluate_activation, ActivationDecision, LiveCapability},
    commands::GAME_PRICE_COMMAND,
    custom_commands::reserved_command_names,
    CommandDefinition,
};
use two_bot_discord::{executor::ActionExecutor, DiscordError};

pub(crate) const CHANNEL_SETTING: &str = "TWO_START_CARD_CHANNEL_ID";
/// Every card starts with this text; it is how the card finds itself again.
const HEAD: &str = "**TWO quick start** — type `/` to use these commands:";
const FOOT: &str = "This card updates itself. Your picker hides commands you cannot use.";
/// Card limit: one head line, at most six command lines, one foot line.
pub(crate) const MAX_LINES: usize = 8;
const COMMAND_LINES: usize = MAX_LINES - 2;
const LINE_WIDTH: usize = 200;
/// Newest messages scanned (in pages of 100) when looking for the card.
const SCAN_PAGES: usize = 5;

/// What a sync did to the channel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Posted,
    Edited,
    Unchanged,
}

/// Member commands: published, not permission-gated and bot-owned (a custom row
/// can change between publishes, so it never appears on a card).
fn member_commands(defs: &[CommandDefinition]) -> Vec<&str> {
    let builtin = reserved_command_names();
    let mut seen = HashSet::new();
    defs.iter()
        .filter(|def| {
            // `/game-price` is an optional published builtin outside the write reservations.
            def.default_member_permissions.is_none()
                && (builtin.contains(&def.name) || def.name == GAME_PRICE_COMMAND)
        })
        .map(|def| def.name.as_str())
        .filter(|name| seen.insert(*name))
        .collect()
}

/// Render the card: head, wrapped command lines, foot. Never more than
/// [`MAX_LINES`] lines; overflow collapses into a trailing "+N more" line.
pub(crate) fn render(defs: &[CommandDefinition]) -> String {
    render_names(&member_commands(defs))
}

fn render_names(names: &[&str]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut shown = 0;
    for name in names {
        let token = format!("`/{name}`");
        let fits = lines
            .last()
            .is_some_and(|line| line.len() + 1 + token.len() <= LINE_WIDTH);
        if fits {
            if let Some(line) = lines.last_mut() {
                line.push(' ');
                line.push_str(&token);
            }
        } else if lines.len() < COMMAND_LINES {
            lines.push(token);
        } else {
            break;
        }
        shown += 1;
    }
    if shown < names.len() {
        if let Some(last) = lines.last_mut() {
            // The replaced line's commands are hidden too, so count them.
            let hidden = last.matches("`/").count();
            *last = format!("+{} more: type `/` to browse", names.len() - shown + hidden);
        }
    }
    let mut card = vec![HEAD.to_owned()];
    card.extend(lines);
    card.push(FOOT.to_owned());
    card.join("\n")
}

fn card_id(message: &serde_json::Value, bot: u64) -> Option<&str> {
    (message["author"]["id"].as_str() == Some(bot.to_string().as_str())
        && message["content"]
            .as_str()?
            .starts_with("**TWO quick start**"))
    .then(|| message["id"].as_str())
    .flatten()
}

/// Post the card once, then edit it only when its text changed.
pub(crate) async fn sync(
    executor: &ActionExecutor,
    channel: &str,
    bot: u64,
    defs: &[CommandDefinition],
) -> Result<Outcome, DiscordError> {
    let content = render(defs);
    let mut before: Option<String> = None;
    for _ in 0..SCAN_PAGES {
        let page = executor
            .fetch_channel_messages(channel, before.as_deref(), 100)
            .await?;
        if let Some(found) = page.iter().find(|m| card_id(m, bot).is_some()) {
            if found["content"].as_str() == Some(content.as_str()) {
                return Ok(Outcome::Unchanged);
            }
            let id = card_id(found, bot).unwrap_or_default();
            executor
                .edit_message_with_components(channel, id, &content, &[])
                .await?;
            return Ok(Outcome::Edited);
        }
        before = page
            .last()
            .and_then(|m| m["id"].as_str())
            .map(str::to_owned);
        if page.len() < 100 || before.is_none() {
            break;
        }
    }
    executor
        .post_message_with_nonce(channel, &content, &format!("sc:{channel}"))
        .await?;
    Ok(Outcome::Posted)
}

/// The configured start channel, only when the identity may post.
fn configured_channel(setting: Option<&str>, guild: u64, application: u64) -> Option<String> {
    let channel = setting?.parse::<u64>().ok().filter(|id| *id != 0)?;
    matches!(
        evaluate_activation(
            Some(&guild.to_string()),
            Some(&application.to_string()),
            LiveCapability::Announcements
        ),
        ActivationDecision::Permitted(_)
    )
    .then(|| channel.to_string())
}

/// Hook run after a confirmed publication. Best effort: a failure is logged and
/// never fails the publish, and the next publish retries.
pub(crate) async fn after_publish(
    executor: &ActionExecutor,
    guild: u64,
    application: u64,
    defs: Option<&[CommandDefinition]>,
) {
    let setting = std::env::var(CHANNEL_SETTING).ok();
    let (Some(channel), Some(defs)) = (
        configured_channel(setting.as_deref(), guild, application),
        defs,
    ) else {
        return;
    };
    let result = match executor.current_bot_user_id().await {
        Ok(bot) => sync(executor, &channel, bot, defs).await,
        Err(error) => Err(error),
    };
    if result.is_err() {
        tracing::warn!("start card sync failed; details withheld");
    }
}

#[cfg(test)]
#[path = "start_card_tests.rs"]
mod tests;
