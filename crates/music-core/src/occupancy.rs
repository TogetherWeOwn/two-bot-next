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
pub fn classify(complete: bool, continuous: bool, bots: &[bool]) -> Presence {
    if !(complete && continuous) {
        Presence::Unverifiable
    } else if bots.contains(&false) {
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

/// Names one `humans-present` request. The lease epoch keeps answers from crossing sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub epoch: u64,
    pub number: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Ask `humans-present` now and pass the answer back with this request.
    Check(Request),
    /// Pause for the grace period.
    Hold,
    /// Lift the grace pause. A member's own pause still applies.
    Release,
    /// Delete the card, send the silence frames, leave and release the lease.
    End(End),
}

pub struct Occupancy {
    epoch: u64,
    verified_at: u64,
    next_check: u64,
    // The latest request and when it was sent. Every other answer is stale.
    pending: Option<(Request, u64)>,
    requests: u64,
    // The final check's time while paused for the grace.
    grace: Option<u64>,
    idle_timeout: u64,
    idle_since: Option<u64>,
    ended: bool,
}

impl Occupancy {
    /// Start once two-bot has checked that the requester is in the channel.
    pub fn start(epoch: u64, now: u64, idle_timeout: u64) -> Self {
        Self {
            epoch,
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

    /// two-bot saw the last human leave. A lost signal is caught by the next reconcile, and
    /// a signal while a check is in flight waits for that check.
    pub fn signal_empty(&mut self, now: u64) -> Option<Action> {
        if self.ended || self.grace.is_some() || self.pending.is_some() {
            None
        } else if self.expired(now) {
            self.end(End::Unverified)
        } else {
            self.check(now)
        }
    }

    pub fn answer(&mut self, now: u64, request: Request, presence: Presence) -> Option<Action> {
        let (_, sent) = self.pending.filter(|(pending, _)| *pending == request)?;
        self.pending = None;
        if self.expired(now) {
            return self.end(End::Unverified);
        }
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
        self.idle_since = idle.then(|| self.idle_since.unwrap_or(now));
    }

    pub fn tick(&mut self, now: u64) -> Option<Action> {
        if self.ended {
            None
        } else if self.expired(now) {
            self.end(End::Unverified)
        } else if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            self.end(End::Idle)
        } else if now >= self.next_check {
            self.next_check = now.saturating_add(RECONCILE);
            self.check(now)
        } else {
            None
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

    fn expired(&self, now: u64) -> bool {
        now >= self.verified_at.saturating_add(UNVERIFIED_LIMIT)
    }

    fn check(&mut self, now: u64) -> Option<Action> {
        let Some(number) = self.requests.checked_add(1) else {
            return self.end(End::Unverified);
        };
        self.requests = number;
        let request = Request {
            epoch: self.epoch,
            number,
        };
        self.pending = Some((request, now));
        Some(Action::Check(request))
    }

    fn end(&mut self, reason: End) -> Option<Action> {
        self.ended = true;
        self.pending = None;
        Some(Action::End(reason))
    }
}
