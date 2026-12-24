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
/// Allowed difference between this server's clock and Discord's.
const CLOCK_SLACK: time::Duration = time::Duration::minutes(1);
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// A message that is looked for.
pub(crate) struct OwnCard<'a> {
    pub channel_id: &'a str,
    /// This bot's user id.
    pub bot: u64,
    /// When the job started that sent the message.
    pub since: OffsetDateTime,
    /// Of its button or menu.
    pub custom_id: String,
    pub nonce: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Found {
    pub id: String,
    /// Its button or menu is turned off.
    pub disabled: bool,
}

/// What one page of the history shows.
#[derive(Debug, PartialEq)]
pub(crate) enum Look {
    Found(Found),
    /// Not up to this message. Only later ones are left to look at.
    Newer(u64),
    /// Not there at all, or the bot may not read the history. Discord answers
    /// with an empty list then.
    Absent,
}

struct Page {
    found: Option<Found>,
    newest: u64,
    full: bool,
}

impl OwnCard<'_> {
    /// The message was written after this one.
    pub(crate) fn start(&self) -> u64 {
        id_at(self.since - CLOCK_SLACK)
    }

    /// What this page of the channel shows, if every message between
    /// [`Self::start`] and the page has been looked at. The message was sent less
    /// than `sent_within` after `since`.
    pub(crate) fn look(
        &self,
        history: &Value,
        sent_within: time::Duration,
    ) -> Result<Look, DiscordError> {
        let page = read_history(self, history)?;
        let more = page.full && page.newest < id_at(self.since + sent_within + CLOCK_SLACK);
        Ok(match page.found {
            Some(found) => Look::Found(found),
            None if more => Look::Newer(page.newest.max(self.start())),
            None => Look::Absent,
        })
    }
}

impl ActionExecutor {
    /// Read the first page of the messages after `after`. What was written later
    /// makes no search longer.
    pub(crate) async fn messages_after(
        &self,
        channel_id: &str,
        after: u64,
        in_turn: bool,
    ) -> Result<Value, DiscordError> {
        let path = format!("/channels/{channel_id}/messages?limit={PAGE}&after={after}");
        self.read_for_search(&path, in_turn).await
    }

    pub(crate) async fn own_id(&self) -> Result<u64, DiscordError> {
        self.read_for_search("/users/@me", false).await?["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| DiscordError::Unavailable("bot identity unknown".into()))
    }
}

/// An answer that is no message list is `Rejected`, because asking again would
/// not change it.
fn read_history(card: &OwnCard<'_>, history: &Value) -> Result<Page, DiscordError> {
    let unreadable = || DiscordError::Rejected("unreadable message history".into());
    let messages = history.as_array().ok_or_else(unreadable)?;
    let bot = card.bot.to_string();
    let mut page = Page {
        found: None,
        newest: 0,
        full: messages.len() >= PAGE,
    };
    for message in messages {
        let id = message_id(message, card.channel_id).ok_or_else(unreadable)?;
        page.newest = page.newest.max(id);
        let control = control(message, &card.custom_id);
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
