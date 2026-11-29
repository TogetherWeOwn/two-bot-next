//! Bounded handoff from RSVP execution to the Game Night worker.

use tokio::sync::mpsc;

use crate::{internal_actions::sign_post, RsvpRecord, RsvpStatus, RsvpTransition};

pub fn sign(key: &[u8], timestamp: &str, id: &str, raw: &[u8]) -> String {
    sign_post("/game-night/v1", key, timestamp, id, raw)
}

pub struct RsvpNotice {
    pub member_id: String,
    pub interaction_id: u64,
    pub status: RsvpStatus,
    pub occurred_at: String,
}

#[derive(Debug)]
pub struct RsvpWebhook {
    guild_id: String,
    event_id: String,
    sender: mpsc::Sender<RsvpNotice>,
}

impl RsvpWebhook {
    pub fn channel(guild_id: String, event_id: String) -> (Self, mpsc::Receiver<RsvpNotice>) {
        let (sender, receiver) = mpsc::channel(32);
        let webhook = Self {
            guild_id,
            event_id,
            sender,
        };
        (webhook, receiver)
    }

    pub fn changed(&self, record: &RsvpRecord, transition: &RsvpTransition, interaction_id: u64) {
        if self.guild_id != record.guild_id
            || self.event_id != record.event_id
            || !(transition.is_new() || transition.changed())
        {
            return;
        }
        match self.sender.try_reserve() {
            Ok(permit) => permit.send(RsvpNotice {
                member_id: record.user_id.clone(),
                interaction_id,
                status: transition.current,
                occurred_at: record.responded_at.clone(),
            }),
            Err(_) => tracing::warn!("game night RSVP notice dropped"),
        }
    }
}
