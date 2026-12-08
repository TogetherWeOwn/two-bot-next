//! Card message lifecycle: one nonce-enforced create, controls decoded from `custom_id`,
//! and crash recovery that finds a session's card by the opaque marker every edit carries.
use std::time::{Duration, Instant};

use rand::seq::IndexedRandom;
use serde_json::{json, Value};

use crate::card::{render, Card, Rendered};

/// Local cutoff for same-nonce retries. Discord dedupes enforced nonces only for "the past few
/// minutes", so past this the caller recovers the card from message history instead.
pub const NONCE_TRUST_SECS: u64 = 120;
const MARKER_CHARS: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Previous,
    Play,
    Pause,
    Skip,
    Stop,
    Queue,
    QueuePrev,
    QueueNext,
    QueueLast,
    History,
    Shuffle,
    LoopOff,
    LoopTrack,
    LoopQueue,
    SeekBack,
    SeekForward,
    Favorite,
    /// The queue view's buttons, numbered by row on the open page.
    Top1,
    Top2,
    Top3,
    Top4,
    Remove1,
    Remove2,
    Remove3,
    Remove4,
    /// The ended card's buttons, which the Worker answers: no player is left.
    Restore,
    Autoplay,
    Join,
}

impl Action {
    /// `(to top, row)` for a queue row button.
    pub fn queue_row(self) -> Option<(bool, usize)> {
        Some(match self {
            Self::Top1 => (true, 0),
            Self::Top2 => (true, 1),
            Self::Top3 => (true, 2),
            Self::Top4 => (true, 3),
            Self::Remove1 => (false, 0),
            Self::Remove2 => (false, 1),
            Self::Remove3 => (false, 2),
            Self::Remove4 => (false, 3),
            _ => return None,
        })
    }
}

const ACTIONS: [(&str, Action); 28] = [
    ("previous", Action::Previous),
    ("play", Action::Play),
    ("pause", Action::Pause),
    ("skip", Action::Skip),
    ("stop", Action::Stop),
    ("queue", Action::Queue),
    ("queue_prev", Action::QueuePrev),
    ("queue_next", Action::QueueNext),
    ("queue_last", Action::QueueLast),
    ("history", Action::History),
    ("shuffle", Action::Shuffle),
    ("loop_off", Action::LoopOff),
    ("loop_track", Action::LoopTrack),
    ("loop_queue", Action::LoopQueue),
    ("seek_back", Action::SeekBack),
    ("seek_forward", Action::SeekForward),
    ("favorite", Action::Favorite),
    ("top1", Action::Top1),
    ("top2", Action::Top2),
    ("top3", Action::Top3),
    ("top4", Action::Top4),
    ("remove1", Action::Remove1),
    ("remove2", Action::Remove2),
    ("remove3", Action::Remove3),
    ("remove4", Action::Remove4),
    ("restore", Action::Restore),
    ("autoplay", Action::Autoplay),
    ("join", Action::Join),
];

/// A fresh random marker for one session's card. Record it durably with the lease before the
/// first create; it is both the create nonce and the marker in every button `custom_id`.
pub fn new_marker(rng: &mut impl rand::Rng) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..MARKER_CHARS)
        .filter_map(|_| ALPHABET.choose(rng).map(|&b| b as char))
        .collect()
}

fn is_marker(marker: &str) -> bool {
    marker.len() == MARKER_CHARS
        && marker
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// A card button press: `twm:<marker>:<revision>:<action>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Control<'a> {
    pub marker: &'a str,
    pub revision: u64,
    pub action: Action,
}

impl<'a> Control<'a> {
    pub fn parse(custom_id: &'a str) -> Option<Self> {
        let mut parts = custom_id.strip_prefix("twm:")?.split(':');
        let (marker, revision, name) = (parts.next()?, parts.next()?, parts.next()?);
        let action = ACTIONS.iter().find(|(known, _)| *known == name)?.1;
        let digits = !revision.is_empty() && revision.bytes().all(|b| b.is_ascii_digit());
        if parts.next().is_some() || !digits || !is_marker(marker) {
            return None;
        }
        let revision = revision.parse().ok()?;
        Some(Self {
            marker,
            revision,
            action,
        })
    }
}

/// The first post. The card's own marker is the nonce, so the nonce and the controls can never
/// name different sessions, and a retry inside [`NONCE_TRUST_SECS`] returns the same message.
pub fn create(card: &Card) -> Option<Rendered> {
    let mut rendered = is_marker(card.marker).then(|| render(card))?;
    rendered.body["nonce"] = json!(card.marker);
    rendered.body["enforce_nonce"] = json!(true);
    Some(rendered)
}

/// After a create with an unknown result, a same-nonce retry is safe only inside the local cutoff
/// on this process's monotonic clock; wall time can roll back. Without the first attempt's
/// instant (after a restart), recover with [`recover`] instead. Call this again at dispatch, after
/// any rate-limit wait, and recover if the request missed the deadline.
pub fn retry_create(first_attempt: Option<Instant>, now: Instant) -> bool {
    let elapsed = first_attempt.and_then(|first| now.checked_duration_since(first));
    elapsed.is_some_and(|elapsed| elapsed < Duration::from_secs(NONCE_TRUST_SECS))
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Recovery {
    /// The oldest card with the marker: adopt it for edits, or delete it at session end.
    pub card: Option<u64>,
    /// Later cards with the same marker, to delete.
    pub duplicates: Vec<u64>,
}

/// Find the card with `marker` among raw Discord message objects from channel history. Only
/// messages this bot wrote in `channel` count, and only their own buttons, never a quoted
/// `referenced_message`. Any other marker, including a newer session's, is left alone.
pub fn recover(bot: u64, channel: u64, marker: &str, messages: &[Value]) -> Recovery {
    // Discord snowflakes are canonical decimal strings; anything else is not our message.
    let id = |value: &Value| {
        value
            .as_str()
            .filter(|id| id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0'))
            .and_then(|id| id.parse::<u64>().ok())
    };
    let mut ids: Vec<u64> = messages
        .iter()
        .filter(|message| id(&message["author"]["id"]) == Some(bot))
        .filter(|message| id(&message["channel_id"]) == Some(channel))
        .filter(|message| carries(&message["components"], marker))
        .filter_map(|message| id(&message["id"]))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut ids = ids.into_iter();
    Recovery {
        card: ids.next(),
        duplicates: ids.collect(),
    }
}

fn carries(components: &Value, marker: &str) -> bool {
    components.as_array().into_iter().flatten().any(|node| {
        let button = node["type"] == 2;
        let id = node["custom_id"]
            .as_str()
            .filter(|_| button)
            .and_then(Control::parse);
        id.is_some_and(|control| control.marker == marker) || carries(&node["components"], marker)
    })
}
