//! Find a message that the bot sent just before it stopped.
//!
//! A kill between Discord accepting a message and the save of its id leaves a
//! message the bot does not know. Match it on its button or menu, which Discord
//! returns for every message: `nonce` is only promised in the reply to the
//! send, so a lookup by nonce alone can miss a message that is there.

use serde_json::Value;
use time::OffsetDateTime;

use crate::{ActionExecutor, DiscordError};

const PAGE: usize = 100;
/// For a caller that keeps others waiting until the search ends.
const PAGES: usize = 3;
/// Allowed difference between this server's clock and Discord's.
const CLOCK_SLACK: time::Duration = time::Duration::minutes(1);
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

pub(super) struct OwnCard<'a> {
    pub channel_id: &'a str,
    /// This bot's user id, if the caller has it.
    pub bot: Option<u64>,
    /// When the job started that sent the message.
    pub since: OffsetDateTime,
    /// Of its button or menu.
    pub custom_id: &'a str,
    pub nonce: &'a str,
}

/// What one page of the history shows.
#[derive(Debug, PartialEq)]
pub(super) enum Look {
    Found(String),
    /// Not here. The next page has the messages before this one.
    Older(u64),
    /// Not there at all, or the bot may not read the history. Discord answers
    /// with an empty list then.
    Absent,
}

impl ActionExecutor {
    /// The id of the bot's message with this button or menu, from up to
    /// [`PAGES`] pages of the channel's history.
    pub(crate) async fn find_own_card(
        &self,
        channel_id: &str,
        bot: u64,
        since: OffsetDateTime,
        custom_id: &str,
        nonce: &str,
    ) -> Result<Option<String>, DiscordError> {
        let card = OwnCard {
            channel_id,
            bot: Some(bot),
            since,
            custom_id,
            nonce,
        };
        let mut before = None;
        for _ in 0..PAGES {
            match self.look_for_card(&card, before).await? {
                Look::Found(id) => return Ok(Some(id)),
                Look::Older(id) => before = Some(id),
                Look::Absent => return Ok(None),
            }
        }
        tracing::warn!("message history bound reached before the job's start");
        Ok(None)
    }

    /// Read one page, newest messages first. An answer that is no message list
    /// is `Rejected`, because asking again would not change it.
    pub(super) async fn look_for_card(
        &self,
        card: &OwnCard<'_>,
        before: Option<u64>,
    ) -> Result<Look, DiscordError> {
        let unreadable = || DiscordError::Rejected("unreadable message history".into());
        let mut path = format!("/channels/{}/messages?limit={PAGE}", card.channel_id);
        if let Some(id) = before {
            path = format!("{path}&before={id}");
        }
        let Value::Array(page) = self.read_for_search(&path).await? else {
            return Err(unreadable());
        };
        let mut oldest = u64::MAX;
        for message in &page {
            let id = message_id(message, card.channel_id).ok_or_else(unreadable)?;
            oldest = oldest.min(id);
            if (has_control(message, card.custom_id) || message["nonce"] == card.nonce)
                && message["author"]["id"] == self.own_id(card.bot).await?
            {
                return Ok(Look::Found(id.to_string()));
            }
        }
        let started_ms = (card.since - CLOCK_SLACK).unix_timestamp() * 1_000 - DISCORD_EPOCH_MS;
        let reached_start = page.len() < PAGE || ((oldest >> 22) as i64) < started_ms;
        Ok(if reached_start {
            Look::Absent
        } else {
            Look::Older(oldest)
        })
    }

    async fn own_id(&self, known: Option<u64>) -> Result<String, DiscordError> {
        if let Some(id) = known {
            return Ok(id.to_string());
        }
        self.read_for_search("/users/@me").await?["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| DiscordError::Unavailable("bot identity unknown".into()))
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
