//! Every timer of one music session on the lease clock: occupancy, idle-leave and the UDP
//! keepalive. The worker sleeps until `next_wake`, calls `tick` and acts on each action in
//! order. Asking two-bot `humans-present` stays the worker's job; a failed or timed-out
//! request is answered `Unverifiable`.

use crate::occupancy::{self, Occupancy, Presence, Request};

/// Send a keepalive once the voice socket has been silent this long. The container's NAT
/// forgets a silent mapping after about 7 s, and Discord learns the public port only once.
pub const KEEPALIVE: u64 = 2_000;
/// Leave after nothing has played for this long, unless the guild sets its own timeout.
pub const IDLE_TIMEOUT: u64 = 300_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Send one keepalive datagram now.
    Keepalive,
    Occupancy(occupancy::Action),
    /// Nothing played for the idle timeout: delete the card, send the silence frames, leave
    /// and release the lease.
    Idle,
}

pub struct Timers {
    occupancy: Occupancy,
    idle_timeout: u64,
    // When playback last stopped. `None` while a track plays.
    idle_since: Option<u64>,
    last_sent: u64,
    ended: bool,
}

impl Timers {
    /// Start with nothing playing, so the idle clock runs until the first track plays.
    pub fn start(epoch: u64, now: u64, idle_timeout: u64) -> Self {
        Self {
            occupancy: Occupancy::start(epoch, now),
            idle_timeout,
            idle_since: Some(now),
            last_sent: now,
            ended: false,
        }
    }

    /// A datagram left the voice socket: an Opus frame, a silence frame or a keepalive.
    pub fn sent(&mut self, now: u64) {
        self.last_sent = self.last_sent.max(now);
    }

    /// Playback started or stopped. A pause, the grace hold and an empty queue are all idle.
    /// Playback after the idle deadline does not cancel it; the next `tick` leaves.
    pub fn playing(&mut self, now: u64, playing: bool) {
        if playing {
            if !self.idle_due(now) {
                self.idle_since = None;
            }
        } else {
            self.idle_since.get_or_insert(now);
        }
    }

    pub fn signal_empty(&mut self, now: u64) -> Option<Action> {
        if self.ended {
            return None;
        }
        let action = self.occupancy.signal_empty(now);
        self.occupancy_action(action)
    }

    pub fn answer(&mut self, now: u64, request: Request, presence: Presence) -> Option<Action> {
        if self.ended {
            return None;
        }
        let action = self.occupancy.answer(now, request, presence);
        self.occupancy_action(action)
    }

    /// Everything due at `now`. An ending is returned alone, and nothing follows it.
    pub fn tick(&mut self, now: u64) -> Vec<Action> {
        if self.ended {
            return Vec::new();
        }
        if self.idle_due(now) {
            self.ended = true;
            return vec![Action::Idle];
        }
        let action = self.occupancy.tick(now);
        let occupancy = self.occupancy_action(action);
        if self.ended {
            return occupancy.into_iter().collect();
        }
        let keepalive = now >= self.last_sent.saturating_add(KEEPALIVE);
        if keepalive {
            self.last_sent = now;
        }
        keepalive
            .then_some(Action::Keepalive)
            .into_iter()
            .chain(occupancy)
            .collect()
    }

    /// When `tick` next has work to do. `None` once the session has ended.
    pub fn next_wake(&self) -> Option<u64> {
        let keepalive = self.last_sent.saturating_add(KEEPALIVE);
        let idle = self
            .idle_since
            .map_or(u64::MAX, |since| since.saturating_add(self.idle_timeout));
        let occupancy = self.occupancy.next_wake()?;
        (!self.ended).then_some(keepalive.min(idle).min(occupancy))
    }

    fn idle_due(&self, now: u64) -> bool {
        self.idle_since
            .is_some_and(|since| now >= since.saturating_add(self.idle_timeout))
    }

    fn occupancy_action(&mut self, action: Option<occupancy::Action>) -> Option<Action> {
        self.ended |= matches!(action, Some(occupancy::Action::End(_)));
        action.map(Action::Occupancy)
    }
}
