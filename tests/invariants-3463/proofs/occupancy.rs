
/// `run.sh` appends this to a copy of `crates/music-core/src/occupancy.rs` and replaces one calculation, see
/// `next_multiple`. Each proof starts from any state `valid` allows, and the first proof shows that no event
/// leaves `valid`.
#[cfg(kani)]
pub mod proofs {
    use super::*;

    /// 2^40 ms is 34 years.
    pub fn clock() -> u64 {
        let now = kani::any();
        kani::assume(now < 1 << 40);
        now
    }

    /// `run.sh` puts this in place of `(ran / RECONCILE + 1) * RECONCILE`, which no solver finishes.
    /// That is the next multiple of `RECONCILE` after `ran`, so it lies in this range. The proofs
    /// allow every value in the range, which is more than the real code can produce.
    pub fn next_multiple(ran: u64) -> u64 {
        let next = kani::any();
        kani::assume(ran < next && next <= ran + RECONCILE);
        next
    }

    fn request() -> Request {
        Request {
            epoch: kani::any(),
            number: kani::any(),
        }
    }

    fn presence() -> Presence {
        match kani::any::<u8>() % 3 {
            0 => Presence::Occupied,
            1 => Presence::Empty,
            _ => Presence::Unverifiable,
        }
    }

    fn mode() -> EmptyMode {
        match kani::any::<u8>() % 3 {
            0 => EmptyMode::Leave,
            1 => EmptyMode::Pause,
            _ => EmptyMode::Play,
        }
    }

    fn valid(room: &Occupancy, now: u64) -> bool {
        room.started <= room.verified_at
            && room.verified_at <= now
            && room.pending.is_none_or(|(_, sent, _)| sent <= now)
            && room.grace.is_none_or(|deadline| deadline <= now + GRACE)
            && room.next_check <= now + RECONCILE
            && !(room.ended && room.pending.is_some())
    }

    pub fn room(now: u64) -> Occupancy {
        let room = Occupancy {
            epoch: kani::any(),
            started: clock(),
            verified_at: clock(),
            next_check: clock(),
            pending: kani::any::<bool>().then(|| (request(), clock(), kani::any())),
            requests: kani::any(),
            grace: kani::any::<bool>().then(clock),
            parked: kani::any(),
            mode: mode(),
            ended: kani::any(),
        };
        kani::assume(valid(&room, now));
        room
    }

    /// One event at `now`: a timer, an "everyone left" signal, or an answer.
    fn event(room: &mut Occupancy, now: u64) -> Option<Action> {
        match kani::any::<u8>() % 3 {
            0 => room.tick(now),
            1 => room.signal_empty(now),
            _ => room.answer(now, request(), presence()),
        }
    }

    #[kani::proof]
    fn voice_room_state_stays_valid() {
        let now = clock();
        assert!(valid(&Occupancy::start(kani::any(), now), now));
        let mut room = room(now);
        let later = clock();
        kani::assume(later >= now);
        event(&mut room, later);
        assert!(valid(&room, later));
    }

    #[kani::proof]
    fn voice_room_is_left_as_empty_only_after_a_second_look() {
        let now = clock();
        let mut room = room(now);
        let (pending, grace, parked) = (room.pending, room.grace, room.parked);
        let (request, presence) = (request(), presence());
        let action = room.answer(now, request, presence);
        if action == Some(Action::End(End::Empty)) {
            assert!(presence == Presence::Empty);
            let (asked, sent, _) = pending.unwrap();
            assert!(asked == request);
            assert!(parked || grace.is_some_and(|deadline| sent >= deadline));
        }
        kani::cover!(action == Some(Action::End(End::Empty)));
    }

    #[kani::proof]
    fn voice_room_with_people_is_kept() {
        let now = clock();
        let mut room = room(now);
        kani::assume(!room.ended && now < room.limit() && room.requests < u64::MAX);
        let asked = request();
        let action = room.answer(now, asked, Presence::Occupied);
        assert!(!room.ended && !matches!(action, Some(Action::End(_))));
    }

    #[kani::proof]
    fn voice_room_is_left_after_two_minutes_without_an_answer() {
        let now = clock();
        let mut room = room(now);
        kani::assume(!room.ended && now >= room.verified_at + UNVERIFIED_LIMIT);
        let action = event(&mut room, now);
        assert!(action == Some(Action::End(End::Unverified)) && room.ended);
    }

    /// Only an answer that says who is there restarts the two minutes, from when it was asked.
    #[kani::proof]
    fn voice_room_two_minutes_restart_only_on_a_real_answer() {
        let now = clock();
        let mut room = room(now);
        let (verified, pending) = (room.verified_at, room.pending);
        let presence = presence();
        if kani::any() {
            room.answer(now, request(), presence);
        } else if kani::any() {
            room.tick(now);
        } else {
            room.signal_empty(now);
        }
        if room.verified_at != verified {
            assert!(presence != Presence::Unverifiable);
            assert!(pending.is_some_and(|(_, sent, _)| room.verified_at == sent));
        }
    }

    #[kani::proof]
    fn voice_room_ends_once() {
        let now = clock();
        let mut room = room(now);
        kani::assume(room.ended);
        assert!(event(&mut room, now).is_none());
        assert!(room.ended && room.next_wake().is_none());
    }

    #[kani::proof]
    fn voice_room_timer_never_fires_early_or_spins() {
        let now = clock();
        let mut room = room(now);
        let wake = room.next_wake();
        let (checks, asked) = (room.next_check, room.requests);
        let action = room.tick(now);
        if wake.is_none_or(|wake| now < wake) {
            assert!(action.is_none() && room.next_check == checks && room.requests == asked);
        }
        assert!(room.next_wake().is_none_or(|wake| wake > now));
        kani::cover!(wake.is_some_and(|wake| now >= wake));
    }
}
