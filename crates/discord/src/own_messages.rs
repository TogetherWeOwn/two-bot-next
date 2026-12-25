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
/// So many [`Look::Unclear`] answers end no search. The next one is taken at its word.
const UNCLEAR_ANSWERS: i32 = 3;

/// A message that is looked for.
pub(crate) struct OwnCard<'a> {
    pub channel_id: &'a str,
    /// This bot's user id.
    pub bot: u64,
    /// When the job started that sent the message, on this server's clock.
    pub since: OffsetDateTime,
    /// The id of the command that started the job. It has the time on Discord's clock.
    pub command: Option<u64>,
    /// The message was sent this long after the start at most.
    pub sent_within: time::Duration,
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
    Absent,
    /// The page does not say. It is empty, as for a bot that may not read the history, it
    /// is no message list, or the message can be in a row that cannot be read.
    Unclear,
}

/// How long a search rests after so many unclear answers in all. The first one can be a
/// single bad answer. A channel that stays unclear is read four times in half an hour.
pub(crate) fn rest_after(unclear: i32) -> time::Duration {
    match unclear {
        ..=1 => time::Duration::ZERO,
        2 => time::Duration::minutes(10),
        _ => time::Duration::minutes(20),
    }
}

impl OwnCard<'_> {
    /// The ids that the message can have. If the two clocks differ, both count.
    fn ids(&self) -> std::ops::Range<u64> {
        let here = id_at(self.since);
        let there = self.command.unwrap_or(here);
        let start = here.min(there).saturating_sub(ids_in(CLOCK_SLACK));
        let sent = ids_in(self.sent_within + CLOCK_SLACK);
        start..here.max(there).saturating_add(sent)
    }

    /// The message was written after this one.
    pub(crate) fn start(&self) -> u64 {
        self.ids().start
    }

    /// What this page of the channel shows, if every message between [`Self::start`] and
    /// `after` has been looked at. `unclear` answers so far did not say anything.
    pub(crate) fn look(&self, history: &Value, after: u64, unclear: i32) -> Look {
        let messages = history.as_array().map_or(&[][..], Vec::as_slice);
        let bot = self.bot.to_string();
        let possible = after..self.ids().end;
        let (mut newest, mut hidden) = (0, messages.is_empty());
        for message in messages {
            let Some(id) = message_id(message, self.channel_id) else {
                hidden |= snowflake(&message["id"]).is_none_or(|id| possible.contains(&id));
                continue;
            };
            newest = newest.max(id);
            let control = control(message, &self.custom_id);
            let ours = control.is_some() || message["nonce"] == self.nonce;
            if ours && message["author"]["id"] == bot {
                return Look::Found(Found {
                    id: id.to_string(),
                    disabled: control.is_some_and(|control| control["disabled"] == true),
                });
            }
        }
        let more = messages.len() >= PAGE && newest != 0;
        let all_before = more && newest <= after;
        if hidden && !all_before && unclear < UNCLEAR_ANSWERS {
            Look::Unclear
        } else if more && newest < possible.end {
            Look::Newer(newest.max(after))
        } else {
            Look::Absent
        }
    }
}

impl ActionExecutor {
    /// Read the first page of the messages after `after`. What was written later
    /// makes no search longer. If Discord refuses, there is no message list.
    pub(crate) async fn messages_after(
        &self,
        channel_id: &str,
        after: u64,
        in_turn: bool,
    ) -> Result<Value, DiscordError> {
        let path = format!("/channels/{channel_id}/messages?limit={PAGE}&after={after}");
        match self.read_for_search(&path, in_turn).await {
            Err(DiscordError::Rejected(_)) => Ok(Value::Null),
            answer => answer,
        }
    }

    pub(crate) async fn own_id(&self) -> Result<u64, DiscordError> {
        self.read_for_search("/users/@me", false).await?["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| DiscordError::Unavailable("bot identity unknown".into()))
    }
}

/// The lowest message id that Discord gives at `time`.
fn id_at(time: OffsetDateTime) -> u64 {
    let ms = time.unix_timestamp() * 1_000 - DISCORD_EPOCH_MS;
    u64::try_from(ms).unwrap_or(0) << 22
}

/// How far the ids go up in this time.
fn ids_in(time: time::Duration) -> u64 {
    u64::try_from(time.whole_milliseconds()).unwrap_or(0) << 22
}

fn snowflake(value: &Value) -> Option<u64> {
    let text = value.as_str()?;
    let id = text.parse::<u64>().ok()?;
    (id != 0 && id.to_string() == text).then_some(id)
}

/// The message id of a well-formed history row of this channel.
fn message_id(row: &Value, channel_id: &str) -> Option<u64> {
    let nonce = &row["nonce"];
    let known_nonce = nonce.is_null() || nonce.is_string() || nonce.is_i64() || nonce.is_u64();
    let sender = snowflake(&row["author"]["id"]);
    snowflake(&row["id"])
        .filter(|_| sender.is_some() && known_nonce && row["channel_id"] == channel_id)
}

fn control<'a>(message: &'a Value, custom_id: &str) -> Option<&'a Value> {
    let children = |value: &'a Value| value["components"].as_array().into_iter().flatten();
    children(message)
        .flat_map(children)
        .find(|control| control["custom_id"] == custom_id)
}
