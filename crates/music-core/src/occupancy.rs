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
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Occupied,
    Empty,
    Unverifiable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    Empty,
    Unverified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EmptyMode {
    Leave,
    Pause,
    Play,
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
    /// Keep the voice connection and release the stream after the grace.
    Park,
    /// Delete the card, send the silence frames, leave and release the lease.
    End(End),
}

/// Every time is one monotonic millisecond clock for the lease, and every event, including
/// a `next_wake` timer, passes its current reading.
pub struct Occupancy {
    epoch: u64,
    // Reconcile slots fall every `RECONCILE` after this.
    started: u64,
    verified_at: u64,
    next_check: u64,
    // The latest request, when it was sent, and whether an empty signal followed it. Every
    // other answer is stale.
    pending: Option<(Request, u64, bool)>,
    requests: u64,
    // The final check's time while paused for the grace.
    grace: Option<u64>,
    parked: bool,
    mode: EmptyMode,
    ended: bool,
}

impl Occupancy {
    /// Start once two-bot has checked that the requester is in the channel.
    pub fn start(epoch: u64, now: u64) -> Self {
        Self {
            epoch,
            started: now,
            verified_at: now,
            next_check: now.saturating_add(RECONCILE),
            pending: None,
            requests: 0,
            grace: None,
            parked: false,
            mode: EmptyMode::Leave,
            ended: false,
        }
    }

    pub fn set_empty_mode(&mut self, mode: EmptyMode) {
        self.mode = mode;
    }

    /// two-bot saw the last human leave. A lost signal is caught by the next reconcile. A
    /// check in flight absorbs the signal, and the signed transport rejects replays.
    pub fn signal_empty(&mut self, now: u64) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        if let Some((_, _, signalled)) = &mut self.pending {
            *signalled = true;
            return None;
        }
        self.grace
            .is_none_or(|deadline| now >= deadline)
            .then(|| self.check(now))
            .flatten()
    }

    pub fn answer(&mut self, now: u64, request: Request, presence: Presence) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        let (_, sent, signalled) = self.pending.filter(|(pending, ..)| *pending == request)?;
        self.pending = None;
        // An `Occupied` sample that a later empty signal contradicts proves nothing.
        if presence == Presence::Empty || (presence == Presence::Occupied && !signalled) {
            self.verified_at = self.verified_at.max(sent);
        }
        match (presence, self.grace) {
            (Presence::Occupied, _) if signalled => self.check(now),
            // Once the grace is over, only the final check can cancel teardown.
            (Presence::Occupied, Some(deadline)) if sent < deadline && now >= deadline => None,
            (Presence::Occupied, _) => self.release(),
            (Presence::Empty, _) if self.mode == EmptyMode::Play => self.release(),
            (Presence::Empty, _) if self.parked && self.mode == EmptyMode::Leave => {
                self.end(End::Empty)
            }
            (Presence::Empty, _) if self.parked => None,
            (Presence::Empty, None) => {
                self.grace = Some(now.saturating_add(GRACE));
                Some(Action::Hold)
            }
            (Presence::Empty, Some(deadline)) if sent >= deadline => {
                if self.mode == EmptyMode::Leave {
                    return self.end(End::Empty);
                }
                self.grace = None;
                self.parked = true;
                Some(Action::Park)
            }
            (Presence::Unverifiable, Some(deadline)) if sent >= deadline => {
                self.end(End::Unverified)
            }
            _ => None,
        }
    }

    fn release(&mut self) -> Option<Action> {
        let held = self.grace.take().is_some() || self.parked;
        self.parked = false;
        held.then_some(Action::Release)
    }

    pub fn tick(&mut self, now: u64) -> Option<Action> {
        if let Some(end) = self.overdue(now) {
            return end;
        }
        let final_due = self.final_due(now);
        if now >= self.next_check {
            // A late timer keeps the fixed slots: advance to the first one after `now`.
            let slots = now.saturating_sub(self.started) / RECONCILE;
            self.next_check = self
                .started
                .saturating_add(slots.saturating_add(1).saturating_mul(RECONCILE));
        } else if !final_due {
            return None;
        }
        match self.pending {
            // A request in flight serves a reconcile until it has had a full interval.
            // Replace it as soon as it has had that interval, not a slot later.
            Some((_, sent, _)) if !final_due && now < sent.saturating_add(RECONCILE) => {
                self.next_check = self.next_check.min(sent.saturating_add(RECONCILE));
                None
            }
            // An unanswered request counts as unverifiable before the next one replaces it.
            Some((request, ..)) => self
                .answer(now, request, Presence::Unverifiable)
                .or_else(|| self.check(now)),
            None => self.check(now),
        }
    }

    fn final_due(&self, now: u64) -> bool {
        let sent_after = |deadline| self.pending.is_some_and(|(_, sent, _)| sent >= deadline);
        self.grace
            .is_some_and(|deadline| now >= deadline && !sent_after(deadline))
    }

    /// When `tick` next has work to do: a reconcile, the grace's final check, or a limit.
    pub fn next_wake(&self) -> Option<u64> {
        let final_check = self.grace.filter(|deadline| self.final_due(*deadline));
        let wake = final_check.map_or(self.limit(), |deadline| deadline.min(self.limit()));
        (!self.ended).then_some(wake.min(self.next_check))
    }

    // `Some(None)` once ended, so a caller returns without acting.
    fn overdue(&mut self, now: u64) -> Option<Option<Action>> {
        if self.ended {
            return Some(None);
        }
        (now >= self.limit()).then(|| self.end(End::Unverified))
    }

    // The two-minute limit, or a fixed reply deadline one grace after the final check is due.
    fn limit(&self) -> u64 {
        let limit = self.verified_at.saturating_add(UNVERIFIED_LIMIT);
        self.grace
            .map_or(limit, |deadline| limit.min(deadline.saturating_add(GRACE)))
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
        self.pending = Some((request, now, false));
        Some(Action::Check(request))
    }

    fn end(&mut self, reason: End) -> Option<Action> {
        self.ended = true;
        self.pending = None;
        Some(Action::End(reason))
    }
}
