
/// `run.sh` appends this to a byte-for-byte copy of `crates/music-core/src/timers.rs`. Each proof
/// starts from any state.
#[cfg(kani)]
mod proofs {
    use super::*;
    use crate::occupancy::proofs::{clock, room};

    fn timers(now: u64) -> Timers {
        Timers {
            occupancy: room(now),
            idle_timeout: clock(),
            idle_since: kani::any::<bool>().then(clock),
            last_sent: clock(),
            ended: kani::any(),
        }
    }

    /// Whatever the occupancy timer may answer. The two proofs that use it hold for every answer.
    fn any_tick(_: &mut Occupancy, _: u64) -> Option<occupancy::Action> {
        match kani::any::<u8>() % 4 {
            0 => None,
            1 => Some(occupancy::Action::Hold),
            2 => Some(occupancy::Action::End(occupancy::End::Empty)),
            _ => Some(occupancy::Action::Check(Request {
                epoch: kani::any(),
                number: kani::any(),
            })),
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(crate::occupancy::Occupancy::tick, any_tick)]
    fn voice_socket_is_never_silent_past_two_seconds() {
        let now = clock();
        let mut timers = timers(now);
        let silent_since = timers.last_sent;
        if let Some(wake) = timers.next_wake() {
            assert!(wake <= silent_since + KEEPALIVE);
        }
        kani::assume(!timers.ended && now >= silent_since + KEEPALIVE);
        let actions = timers.tick(now);
        assert!(timers.ended || (actions[0] == Action::Keepalive && timers.last_sent == now));
        kani::cover!(!timers.ended);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(crate::occupancy::Occupancy::tick, any_tick)]
    fn voice_session_leaves_when_idle() {
        let now = clock();
        let mut timers = timers(now);
        let since = clock();
        timers.idle_since = Some(since);
        kani::assume(!timers.ended && now >= since + timers.idle_timeout);
        timers.playing(now, true);
        let actions = timers.tick(now);
        assert!(actions.len() == 1 && actions[0] == Action::Idle && timers.ended);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(crate::occupancy::Occupancy::tick, any_tick)]
    fn voice_session_does_nothing_after_its_end() {
        let now = clock();
        let mut timers = timers(now);
        timers.ended = true;
        assert!(timers.next_wake().is_none());
        assert!(timers.signal_empty(now).is_none());
        assert!(timers.tick(now).is_empty() && timers.ended);
    }
}
