//! Card message lifecycle: one nonce-enforced create, controls decoded from `custom_id`,
//! and crash recovery that finds a session's card by the marker every edit carries.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::card::{render, Card, Rendered};
use crate::lease::Session;

/// Discord enforces a nonce only for "the past few minutes"; after this, scan instead of retrying.
pub const NONCE_TRUST_SECS: u64 = 120;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Previous,
    Play,
    Pause,
    Skip,
    Stop,
    Queue,
    Shuffle,
    Loop,
    Favorite,
}

const ACTIONS: [(&str, Action); 9] = [
    ("previous", Action::Previous),
    ("play", Action::Play),
    ("pause", Action::Pause),
    ("skip", Action::Skip),
    ("stop", Action::Stop),
    ("queue", Action::Queue),
    ("shuffle", Action::Shuffle),
    ("loop", Action::Loop),
    ("favorite", Action::Favorite),
];

/// A card button press: `twm:<epoch>:<revision>:<action>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Control {
    pub epoch: u64,
    pub revision: u64,
    pub action: Action,
}

impl Control {
    pub fn parse(custom_id: &str) -> Option<Self> {
        let mut parts = custom_id.strip_prefix("twm:")?.split(':');
        let (epoch, revision, name) = (parts.next()?, parts.next()?, parts.next()?);
        let action = ACTIONS.iter().find(|(known, _)| *known == name)?.1;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if parts.next().is_some() || !digits(epoch) || !digits(revision) {
            return None;
        }
        let (epoch, revision) = (epoch.parse().ok()?, revision.parse().ok()?);
        Some(Self {
            epoch,
            revision,
            action,
        })
    }
}

/// The first post. The same session always yields the same nonce, so a retry inside
/// [`NONCE_TRUST_SECS`] returns the existing message instead of posting a second card.
pub fn create(session: &Session, card: &Card) -> Rendered {
    let mut rendered = render(card);
    let key = format!("{}:{}:{}", session.guild, session.channel, session.epoch);
    let digest = Sha256::digest(key);
    let hex: String = digest[..10]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    rendered.body["nonce"] = json!(format!("twm{hex}"));
    rendered.body["enforce_nonce"] = json!(true);
    rendered
}

/// After a create with an unknown result, retry with the same nonce while Discord still
/// enforces it. Otherwise scan this identity's own recent messages with [`recover`].
pub fn retry_create(first_attempt_at: u64, now: u64) -> bool {
    now.saturating_sub(first_attempt_at) < NONCE_TRUST_SECS
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Recovery {
    /// The oldest card for the epoch: adopt it for edits, or delete it at session end.
    pub card: Option<u64>,
    /// Later cards for the same epoch, to delete.
    pub duplicates: Vec<u64>,
}

/// Find the card for `epoch` among this identity's own `(message id, message)` pairs.
/// Cards from any other epoch, including a newer session's card, are left alone.
pub fn recover(epoch: u64, messages: &[(u64, &Value)]) -> Recovery {
    let mut ids: Vec<u64> = messages
        .iter()
        .filter(|(_, message)| marker(message) == Some(epoch))
        .map(|(id, _)| *id)
        .collect();
    ids.sort_unstable();
    let mut ids = ids.into_iter();
    Recovery {
        card: ids.next(),
        duplicates: ids.collect(),
    }
}

fn marker(value: &Value) -> Option<u64> {
    match value {
        Value::Object(map) => map
            .get("custom_id")
            .and_then(Value::as_str)
            .and_then(Control::parse)
            .map(|control| control.epoch)
            .or_else(|| map.values().find_map(marker)),
        Value::Array(items) => items.iter().find_map(marker),
        _ => None,
    }
}
