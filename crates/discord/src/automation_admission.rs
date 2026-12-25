//! Process-local admission, independent of the durable event replay fences.

use std::{collections::HashMap, time::Duration};
use tokio::time::Instant;

pub(crate) const COOLDOWN: Duration = Duration::from_secs(5);
const MAX_GUILDS: usize = 16;
const MAX_ACTORS_PER_GUILD: usize = 1024;

#[derive(Debug, Default)]
pub(crate) struct ActorCooldowns {
    guilds: HashMap<u64, HashMap<u64, (u64, Instant)>>,
}

impl ActorCooldowns {
    /// Refused events and retries do not extend the fixed window. A retry of
    /// the admitted event must still reach the service's durable replay guard.
    /// Never evict a live actor to admit a new one.
    ///
    /// `now` may be up to one [`COOLDOWN`] in the past, for an event that waited. So an
    /// ended window stays for as long, and does not count as a live actor.
    pub(crate) fn admit(&mut self, guild: u64, actor: u64, event: u64, now: Instant) -> bool {
        self.guilds.retain(|_, actors| {
            actors.retain(|_, (_, until)| *until + COOLDOWN > now);
            !actors.is_empty()
        });
        if !self.guilds.contains_key(&guild) && self.guilds.len() >= MAX_GUILDS {
            return false;
        }
        let actors = self.guilds.entry(guild).or_default();
        if let Some((previous, _)) = actors.get(&actor).filter(|(_, until)| *until > now) {
            return *previous == event;
        }
        if actors.values().filter(|(_, until)| *until > now).count() >= MAX_ACTORS_PER_GUILD {
            return false;
        }
        actors.insert(actor, (event, now + COOLDOWN));
        true
    }

    /// Forget an event that was admitted here but refused by a stored attempt:
    /// another event's window, or its own earlier delivery to another process.
    /// A refused event must not start a window of its own.
    pub(crate) fn release(&mut self, guild: u64, actor: u64, event: u64) {
        if let Some(actors) = self.guilds.get_mut(&guild) {
            if actors.get(&actor).is_some_and(|(held, _)| *held == event) {
                actors.remove(&actor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn fixed_window_allows_same_event_without_extending_on_retry_or_refusal() {
        let mut cooldowns = ActorCooldowns::default();
        assert!(cooldowns.admit(1, 2, 3, Instant::now()));
        tokio::time::advance(COOLDOWN - Duration::from_millis(1)).await;
        for _ in 0..1000 {
            assert!(cooldowns.admit(1, 2, 3, Instant::now()));
            assert!(!cooldowns.admit(1, 2, 4, Instant::now()));
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(cooldowns.admit(1, 2, 4, Instant::now()));
        assert!(!cooldowns.admit(1, 2, 3, Instant::now()));
    }

    #[test]
    fn a_released_event_leaves_no_window() {
        let now = Instant::now();
        let mut cooldowns = ActorCooldowns::default();
        assert!(cooldowns.admit(1, 2, 3, now));
        cooldowns.release(1, 2, 4);
        assert!(
            !cooldowns.admit(1, 2, 4, now),
            "event 3 still holds the window"
        );
        cooldowns.release(1, 2, 3);
        assert!(cooldowns.admit(1, 2, 4, now));
    }

    #[test]
    fn actors_guilds_and_surface_instances_are_independent() {
        let now = Instant::now();
        let mut cooldowns = ActorCooldowns::default();
        assert!(cooldowns.admit(1, 2, 3, now));
        assert!(!cooldowns.admit(1, 2, 4, now));
        assert!(cooldowns.admit(1, 5, 4, now));
        assert!(cooldowns.admit(6, 2, 4, now));
        assert!(ActorCooldowns::default().admit(1, 2, 4, now));
    }
}
