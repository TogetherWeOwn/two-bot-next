//! Edit the bot's own messages, and find one it sent just before it stopped.
//!
//! A kill between Discord accepting a message and the save of its id leaves a
//! message the bot does not know. Match it on its button or menu, which Discord
//! returns for every message: `nonce` is only promised in the reply to the
//! send, so a lookup by nonce alone can miss a message that is there.

use serde_json::Value;
use time::OffsetDateTime;

use crate::{ActionExecutor, CloseRefreshEdit, DiscordError};

const PAGE: usize = 100;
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

    /// The messages in a channel since `since`, newest first. Discord answers
    /// with an empty list when the bot may not read the history. An answer that
    /// is no message list is `Rejected`, because asking again would not change
    /// it.
    async fn messages_since(
        &self,
        channel_id: &str,
        since: OffsetDateTime,
    ) -> Result<Vec<Value>, DiscordError> {
        let unreadable = || DiscordError::Rejected("unreadable message history".into());
        let oldest_ms = (since - CLOCK_SLACK).unix_timestamp() * 1_000 - DISCORD_EPOCH_MS;
        let newest_page = format!("/channels/{channel_id}/messages?limit={PAGE}");
        let mut path = newest_page.clone();
        let mut messages = Vec::new();
        for _ in 0..PAGES {
            self.let_waiting_calls_go_first().await;
            let Some(Value::Array(page)) = self.get_json_strict(&path).await? else {
                return Err(unreadable());
            };
            let last_page = page.len() < PAGE;
            let mut reached_start = false;
            for row in page {
                let id = message_id(&row, channel_id).ok_or_else(unreadable)?;
                path = format!("{newest_page}&before={id}");
                reached_start = ((id >> 22) as i64) < oldest_ms;
                messages.push(row);
            }
            if last_page || reached_start {
                return Ok(messages);
            }
        }
        tracing::warn!("message history bound reached before the job's start");
        Ok(messages)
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
        if bot_user_id == 0 {
            return Err(DiscordError::Unavailable("bot identity unknown".into()));
        }
        let bot = bot_user_id.to_string();
        let messages = self.messages_since(channel_id, since).await?;
        let card = messages.iter().find(|card| {
            card["author"]["id"] == bot && (has_control(card, custom_id) || card["nonce"] == nonce)
        });
        Ok(card.and_then(|card| card["id"].as_str().map(str::to_owned)))
    }
}

/// The message id of a well-formed history row of this channel.
fn message_id(row: &Value, channel_id: &str) -> Option<u64> {
    let id = |value: &Value| {
        let text = value.as_str()?;
        let id = text.parse::<u64>().ok()?;
        (id != 0 && id.to_string() == text).then_some(id)
    };
    let nonce = &row["nonce"];
    let known_nonce = nonce.is_null() || nonce.is_string() || nonce.is_i64() || nonce.is_u64();
    let sender = id(&row["author"]["id"]);
    id(&row["id"]).filter(|_| sender.is_some() && known_nonce && row["channel_id"] == channel_id)
}

fn has_control(message: &Value, custom_id: &str) -> bool {
    let children = |value: &Value| value["components"].as_array().cloned().unwrap_or_default();
    children(message)
        .iter()
        .flat_map(children)
        .any(|control| control["custom_id"] == custom_id)
}
