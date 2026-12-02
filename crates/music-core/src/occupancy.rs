//! Who is listening: the auto-leave rules for one music session.
//!
//! Nothing here stores a member. Each `humans-present` answer is applied once and dropped.

/// Reconcile with `humans-present` this often, even while paused or without a signal.
pub const RECONCILE: u64 = 30_000;
/// Wait this long after a confirmed empty channel before the final check.
pub const GRACE: u64 = 30_000;
/// End the session when no authoritative answer has arrived for this long.
pub const UNVERIFIED_LIMIT: u64 = 120_000;

/// The three-state `humans-present` answer. two-bot answers `Unverifiable` unless its voice
/// snapshot is complete and its event stream unbroken, and counts a bot-only channel as
/// `Empty`. A failed request counts as `Unverifiable`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Occupied,
    Empty,
    Unverifiable,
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

/// Every time is one monotonic millisecond clock for the lease, and every event, including
/// a `next_wake` timer, passes its current reading.
pub struct Occupancy {
    epoch: u64,
    verified_at: u64,
    next_check: u64,
    // The latest request and when it was sent. Every other answer is stale.
    pending: Option<(Request, u64)>,
    requests: u64,
    // The final check's time while paused for the grace.
    grace: Option<u64>,
    // The last `channel-empty` signal. An earlier `Occupied` sample is checked again.
    signal_at: u64,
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
            signal_at: 0,
            idle_timeout,
            idle_since: None,
            ended: false,
        }
    }

    /// two-bot saw the last human leave. A lost signal is caught by the next reconcile. A
    /// check in flight absorbs the signal, and the signed transport rejects replays.
    pub fn signal_empty(&mut self, now: u64) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        self.signal_at = self.signal_at.max(now);
        (self.pending.is_none() && self.grace.is_none_or(|deadline| now >= deadline))
            .then(|| self.check(now))
            .flatten()
    }

    pub fn answer(&mut self, now: u64, request: Request, presence: Presence) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        let (_, sent) = self.pending.filter(|(pending, _)| *pending == request)?;
        self.pending = None;
        if presence != Presence::Unverifiable {
            self.verified_at = self.verified_at.max(sent);
        }
        match (presence, self.grace) {
            (Presence::Occupied, _) if sent < self.signal_at => self.check(now),
            (Presence::Occupied, grace) => {
                self.grace = None;
                grace.map(|_| Action::Release)
            }
            (Presence::Empty, None) => {
                self.grace = Some(now.saturating_add(GRACE));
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
    pub fn set_idle(&mut self, now: u64, idle: bool) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        self.idle_since = idle.then(|| self.idle_since.unwrap_or(now));
        None
    }

    pub fn tick(&mut self, now: u64) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        if now < self.next_wake()? {
            return None;
        }
        // An unanswered request counts as unverifiable before the next one replaces it.
        if let Some(end) = self
            .pending
            .and_then(|(request, _)| self.answer(now, request, Presence::Unverifiable))
        {
            return Some(end);
        }
        self.next_check = now.saturating_add(RECONCILE);
        self.check(now)
    }

    /// When `tick` next has work to do: a reconcile, the grace's final check, or a limit.
    pub fn next_wake(&self) -> Option<u64> {
        let limit = self.verified_at.saturating_add(UNVERIFIED_LIMIT);
        let final_check = self
            .grace
            .filter(|deadline| !self.pending.is_some_and(|(_, sent)| sent >= *deadline));
        let wake = [
            Some(self.next_check),
            Some(limit),
            final_check,
            self.idle_deadline(),
        ];
        wake.into_iter().flatten().min().filter(|_| !self.ended)
    }

    fn idle_deadline(&self) -> Option<u64> {
        self.idle_since
            .map(|since| since.saturating_add(self.idle_timeout))
    }

    // `Some(None)` once ended, so a caller returns without acting.
    fn overdue(&mut self, now: u64) -> Option<Option<Action>> {
        if self.ended {
            Some(None)
        } else if now >= self.verified_at.saturating_add(UNVERIFIED_LIMIT) {
            Some(self.end(End::Unverified))
        } else if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            Some(self.end(End::Idle))
        } else {
            None
        }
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
