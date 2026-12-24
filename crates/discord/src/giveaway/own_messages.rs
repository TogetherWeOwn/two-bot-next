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
    /// This bot's user id.
    pub bot: u64,
    /// When the job started that sent the message.
    pub since: OffsetDateTime,
    /// Of its button or menu.
    pub custom_id: &'a str,
    pub nonce: &'a str,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Found {
    pub id: String,
    /// Its button or menu is turned off.
    pub disabled: bool,
}

/// What one page of the history shows.
#[derive(Debug, PartialEq)]
pub(super) enum Look {
    Found(Found),
    /// Not here. The next page has the messages after this one.
    Newer(u64),
    /// Not there at all, or the bot may not read the history. Discord answers
    /// with an empty list then.
    Absent,
}

struct Page {
    found: Option<Found>,
    oldest: u64,
    newest: u64,
    full: bool,
}

impl ActionExecutor {
    /// The id of the bot's message with this button or menu, from up to
    /// [`PAGES`] pages of the channel's history. Newest messages first.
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
            bot,
            since,
            custom_id,
            nonce,
        };
        let mut bound = String::new();
        for _ in 0..PAGES {
            let history = self
                .read_for_search(&history_path(&card, &bound), true)
                .await?;
            let page = read_history(&card, &history)?;
            if let Some(found) = page.found {
                return Ok(Some(found.id));
            }
            if !page.full || page.oldest < id_at(since - CLOCK_SLACK) {
                return Ok(None);
            }
            bound = format!("&before={}", page.oldest);
        }
        tracing::warn!("message history bound reached before the job's start");
        Ok(None)
    }

    /// Read one page of the messages from `card.since` until `sent_within`
    /// later, oldest first. What was written after that makes no search longer.
    pub(super) async fn look_for_card(
        &self,
        card: &OwnCard<'_>,
        sent_within: time::Duration,
        after: Option<u64>,
    ) -> Result<Look, DiscordError> {
        let after = after.unwrap_or_else(|| id_at(card.since - CLOCK_SLACK));
        let path = history_path(card, &format!("&after={after}"));
        let page = read_history(card, &self.read_for_search(&path, false).await?)?;
        let more = page.full && page.newest < id_at(card.since + sent_within + CLOCK_SLACK);
        Ok(match page.found {
            Some(found) => Look::Found(found),
            None if more => Look::Newer(page.newest),
            None => Look::Absent,
        })
    }

    pub(super) async fn own_id(&self) -> Result<u64, DiscordError> {
        self.read_for_search("/users/@me", false).await?["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| DiscordError::Unavailable("bot identity unknown".into()))
    }
}

fn history_path(card: &OwnCard<'_>, bound: &str) -> String {
    format!("/channels/{}/messages?limit={PAGE}{bound}", card.channel_id)
}

/// An answer that is no message list is `Rejected`, because asking again would
/// not change it.
fn read_history(card: &OwnCard<'_>, history: &Value) -> Result<Page, DiscordError> {
    let unreadable = || DiscordError::Rejected("unreadable message history".into());
    let messages = history.as_array().ok_or_else(unreadable)?;
    let bot = card.bot.to_string();
    let mut page = Page {
        found: None,
        oldest: u64::MAX,
        newest: 0,
        full: messages.len() >= PAGE,
    };
    for message in messages {
        let id = message_id(message, card.channel_id).ok_or_else(unreadable)?;
        page.oldest = page.oldest.min(id);
        page.newest = page.newest.max(id);
        let control = control(message, card.custom_id);
        if (control.is_some() || message["nonce"] == card.nonce) && message["author"]["id"] == bot {
            page.found = Some(Found {
                id: id.to_string(),
                disabled: control.is_some_and(|control| control["disabled"] == true),
            });
            break;
        }
    }
    Ok(page)
}

/// The lowest message id that Discord gives at `time`.
fn id_at(time: OffsetDateTime) -> u64 {
    let ms = time.unix_timestamp() * 1_000 - DISCORD_EPOCH_MS;
    u64::try_from(ms).unwrap_or(0) << 22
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

fn control<'a>(message: &'a Value, custom_id: &str) -> Option<&'a Value> {
    let children = |value: &'a Value| value["components"].as_array().into_iter().flatten();
    children(message)
        .flat_map(children)
        .find(|control| control["custom_id"] == custom_id)
}
