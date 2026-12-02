//! Who is listening: the auto-leave rules for one music session.
//!
//! Nothing here stores a member. Each `humans-present` answer is applied once and dropped.

/// Reconcile with `humans-present` this often, even while paused or without a signal.
pub const RECONCILE: u64 = 30_000;
/// Wait this long after a confirmed empty channel before the final check.
pub const GRACE: u64 = 30_000;
/// End the session when no authoritative answer has arrived for this long.
pub const UNVERIFIED_LIMIT: u64 = 120_000;

/// The three-state `humans-present` answer. A failed request counts as `Unverifiable`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Occupied,
    Empty,
    Unverifiable,
}

/// Classify one channel from two-bot's voice cache. Only a complete snapshot with an
/// unbroken event stream is authoritative, and bots never count as listeners.
pub fn classify(
    complete: bool,
    continuous: bool,
    mut bots: impl Iterator<Item = bool>,
) -> Presence {
    if !(complete && continuous) {
        Presence::Unverifiable
    } else if bots.any(|bot| !bot) {
        Presence::Occupied
    } else {
        Presence::Empty
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    Empty,
    Unverified,
    Idle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Ask `humans-present` now and pass the answer back with this request number.
    Check(u64),
    /// Pause for the grace period.
    Hold,
    /// Lift the grace pause. A member's own pause still applies.
    Release,
    /// Delete the card, send the silence frames, leave and release the lease.
    End(End),
}

pub struct Occupancy {
    verified_at: u64,
    next_check: u64,
    // The latest request and when it was sent. Every other answer is stale.
    pending: Option<(u64, u64)>,
    requests: u64,
    // The final check's time while paused for the grace.
    grace: Option<u64>,
    idle_timeout: u64,
    idle_since: Option<u64>,
    ended: bool,
}

impl Occupancy {
    /// Start once two-bot has checked that the requester is in the channel.
    pub fn start(now: u64, idle_timeout: u64) -> Self {
        Self {
            verified_at: now,
            next_check: now.saturating_add(RECONCILE),
            pending: None,
            requests: 0,
            grace: None,
            idle_timeout,
            idle_since: None,
            ended: false,
        }
    }

    /// two-bot saw the last human leave. A lost signal is caught by the next reconcile.
    pub fn signal_empty(&mut self, now: u64) -> Option<Action> {
        (!self.ended && self.grace.is_none()).then(|| self.check(now))
    }

    pub fn answer(&mut self, now: u64, request: u64, presence: Presence) -> Option<Action> {
        let (_, sent) = self.pending.filter(|(id, _)| *id == request)?;
        self.pending = None;
        if presence != Presence::Unverifiable {
            self.verified_at = self.verified_at.max(sent);
        }
        match (presence, self.grace) {
            (Presence::Occupied, grace) => {
                self.grace = None;
                grace.map(|_| Action::Release)
            }
            (Presence::Empty, None) => {
                let deadline = now.saturating_add(GRACE);
                self.grace = Some(deadline);
                self.next_check = deadline;
                Some(Action::Hold)
            }
            (Presence::Empty, Some(deadline)) if sent >= deadline => self.end(End::Empty),
            (Presence::Unverifiable, Some(deadline)) if sent >= deadline => {
                self.end(End::Unverified)
            }
            _ => None,
        }
    }

    /// Whether the queue has nothing left to play.
    pub fn set_idle(&mut self, now: u64, idle: bool) {
        self.idle_since = if idle {
            Some(self.idle_since.unwrap_or(now))
        } else {
            None
        };
    }

    pub fn tick(&mut self, now: u64) -> Option<Action> {
        if self.ended {
            None
        } else if now >= self.verified_at.saturating_add(UNVERIFIED_LIMIT) {
            self.end(End::Unverified)
        } else if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            self.end(End::Idle)
        } else {
            (now >= self.next_check).then(|| self.check(now))
        }
    }

    /// When `tick` next has work to do.
    pub fn next_wake(&self) -> Option<u64> {
        let limit = self.verified_at.saturating_add(UNVERIFIED_LIMIT);
        let wake = self.next_check.min(limit);
        (!self.ended).then(|| self.idle_deadline().map_or(wake, |idle| wake.min(idle)))
    }

    fn idle_deadline(&self) -> Option<u64> {
        self.idle_since
            .map(|since| since.saturating_add(self.idle_timeout))
    }

    fn check(&mut self, now: u64) -> Action {
        self.requests += 1;
        self.pending = Some((self.requests, now));
        self.next_check = now.saturating_add(RECONCILE);
        Action::Check(self.requests)
    }

    fn end(&mut self, reason: End) -> Option<Action> {
        self.ended = true;
        self.pending = None;
        Some(Action::End(reason))
    }
}

/// Send a UDP keepalive this often while paused or between tracks.
pub const KEEPALIVE: u64 = 2_000;
/// The container's NAT forgets a mapping after about 7 s of silence.
pub const NAT_LAPSE: u64 = 6_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Keep {
    /// Nothing is due before this time.
    Wait(u64),
    Send,
    /// The socket was silent past the NAT limit. Reconnect voice before sending more audio.
    Lapsed,
}

pub struct Keepalive {
    last: u64,
}

impl Keepalive {
    pub fn new(now: u64) -> Self {
        Self { last: now }
    }

    /// Record any outbound voice packet, audio or keepalive.
    pub fn sent(&mut self, now: u64) {
        self.last = self.last.max(now);
    }

    pub fn poll(&self, now: u64) -> Keep {
        match now.saturating_sub(self.last) {
            gap if gap > NAT_LAPSE => Keep::Lapsed,
            gap if gap >= KEEPALIVE => Keep::Send,
            _ => Keep::Wait(self.last.saturating_add(KEEPALIVE)),
        }
    }
}
