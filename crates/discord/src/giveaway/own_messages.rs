//! Edit the bot's own messages, and find one it sent just before it stopped.
//!
//! A kill between Discord accepting a message and the save of its id leaves a
//! message the bot does not know. Match it on what Discord returns for every
//! message, its text or its buttons: `nonce` is only promised in the reply to
//! the send, so a lookup by nonce alone can miss a message that is there.

use serde_json::Value;
use time::OffsetDateTime;

use crate::{ActionExecutor, CloseRefreshEdit, DiscordError};

const PAGE: u8 = 100;
/// 1,000 messages since the job started. A channel busier than that can hide
/// the message, and the caller then acts as if it was never sent.
const PAGES: usize = 10;
/// Allowed difference between this server's clock and Discord's.
const CLOCK_SLACK: time::Duration = time::Duration::minutes(1);
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

impl ActionExecutor {
    /// Edit a message and free the send lane for the next call.
    /// [`Self::edit_message_with_components`] keeps it for a minute (#3497).
    pub(crate) async fn edit_own_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        components: &[Value],
    ) -> Result<(), DiscordError> {
        let edit = self
            .edit_message_for_close_refresh(channel_id, message_id, content, components)
            .await;
        match edit {
            CloseRefreshEdit::Edited => Ok(()),
            CloseRefreshEdit::UnknownMessage => {
                Err(DiscordError::Rejected("the message is gone".into()))
            }
            CloseRefreshEdit::Retryable(error) => Err(error),
        }
    }

    /// This bot's messages in a channel since `since`, newest first. Discord
    /// answers with an empty list when the bot may not read the history. An
    /// answer with a malformed row is refused whole, because asking again
    /// would not change it.
    pub(crate) async fn own_messages_since(
        &self,
        channel_id: &str,
        bot_user_id: u64,
        since: OffsetDateTime,
    ) -> Result<Vec<Value>, DiscordError> {
        if bot_user_id == 0 {
            return Err(DiscordError::Unavailable("bot identity unknown".into()));
        }
        let oldest_ms = (since - CLOCK_SLACK).unix_timestamp() * 1_000 - DISCORD_EPOCH_MS;
        let mut own = Vec::new();
        let mut before: Option<u64> = None;
        for _ in 0..PAGES {
            let cursor = before.map(|id| id.to_string());
            let page = self
                .fetch_channel_messages(channel_id, cursor.as_deref(), PAGE)
                .await?;
            let last_page = page.len() < usize::from(PAGE);
            for row in page {
                let (id, author) = message_ids(&row, channel_id)
                    .ok_or_else(|| DiscordError::Rejected("unreadable message history".into()))?;
                before = Some(id);
                if author == bot_user_id {
                    own.push(row);
                }
            }
            let reached_start = before.is_none_or(|id| ((id >> 22) as i64) < oldest_ms);
            if last_page || reached_start {
                return Ok(own);
            }
        }
        tracing::warn!("message history bound reached before the job's start");
        Ok(own)
    }

    /// The id of this bot's message whose button or menu is `custom_id`.
    pub(crate) async fn find_own_card(
        &self,
        channel_id: &str,
        bot_user_id: u64,
        since: OffsetDateTime,
        custom_id: &str,
        nonce: &str,
    ) -> Result<Option<String>, DiscordError> {
        let sent = self
            .own_messages_since(channel_id, bot_user_id, since)
            .await?;
        let card = sent
            .iter()
            .find(|card| has_control(card, custom_id) || card["nonce"] == nonce);
        Ok(card.and_then(|card| card["id"].as_str().map(str::to_owned)))
    }
}

/// The message and author id of a well-formed history row of this channel.
fn message_ids(row: &Value, channel_id: &str) -> Option<(u64, u64)> {
    let id = |value: &Value| {
        let text = value.as_str()?;
        let id = text.parse::<u64>().ok()?;
        (id != 0 && id.to_string() == text).then_some(id)
    };
    let nonce = &row["nonce"];
    let known_nonce = nonce.is_null() || nonce.is_string() || nonce.is_i64() || nonce.is_u64();
    (known_nonce && row["channel_id"] == channel_id)
        .then_some((id(&row["id"])?, id(&row["author"]["id"])?))
}

fn has_control(message: &Value, custom_id: &str) -> bool {
    let children = |value: &Value| value["components"].as_array().cloned().unwrap_or_default();
    children(message)
        .iter()
        .flat_map(children)
        .any(|control| control["custom_id"] == custom_id)
}
