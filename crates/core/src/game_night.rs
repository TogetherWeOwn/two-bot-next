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
        (
            Self {
                guild_id,
                event_id,
                sender,
            },
            receiver,
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsvp_queue_refuses_unscoped_full_and_closed() {
        let (sink, mut receiver) = RsvpWebhook::channel("1".into(), "2".into());
        let mut record = RsvpRecord {
            guild_id: "1".into(),
            event_id: "3".into(),
            user_id: "4".into(),
            status: RsvpStatus::Going,
            responded_at: "fixture".into(),
        };
        let transition = RsvpTransition {
            previous: None,
            previous_responded_at: None,
            current: RsvpStatus::Going,
        };
        sink.changed(&record, &transition, 0);
        assert!(receiver.try_recv().is_err());
        record.event_id = "2".into();
        for id in 1..=33 {
            sink.changed(&record, &transition, id);
        }
        for id in 1..=32 {
            let notice = receiver.try_recv().expect("saved transition");
            assert_eq!(notice.interaction_id, id);
        }
        assert!(receiver.try_recv().is_err());
        receiver.close();
        sink.changed(&record, &transition, 34);
        assert!(receiver.try_recv().is_err());
    }
}
