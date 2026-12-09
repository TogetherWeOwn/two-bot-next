use music_core::occupancy::{self, Presence, Request};
use music_core::timers::{Action, Timers};
use Action::{Idle, Keepalive, Occupancy};
use Presence::Occupied;

const EPOCH: u64 = 3;

#[allow(dead_code)]
fn check(number: u64) -> Action {
    Occupancy(occupancy::Action::Check(Request {
        epoch: EPOCH,
        number,
    }))
}

/// The worker loop: wake on time, send each keepalive and answer each check with `presence`.
/// Returns every other action with its time.
fn run(timers: &mut Timers, until: u64, presence: Presence) -> Vec<(u64, Action)> {
    let mut log = Vec::new();
    for _ in 0..10_000 {
        let Some(at) = timers.next_wake().filter(|at| *at <= until) else {
            return log;
        };
        for action in timers.tick(at) {
            match action {
                Keepalive => timers.sent(at),
                Occupancy(occupancy::Action::Check(request)) => {
                    log.extend(timers.answer(at, request, presence).map(|next| (at, next)));
                }
                other => log.push((at, other)),
            }
        }
    }
    panic!("the timers never settled");
}

#[test]
fn nothing_playing_for_the_idle_timeout_leaves() {
    let mut timers = Timers::start(EPOCH, 0, 45_000);
    timers.playing(10_000, true);
    assert_eq!(run(&mut timers, 20_000, Occupied), []);
    timers.playing(20_000, false);
    // A later stop keeps the idle clock's start.
    timers.playing(25_000, false);
    assert_eq!(run(&mut timers, 1_000_000, Occupied), [(65_000, Idle)]);
    assert_eq!(timers.next_wake(), None);
    assert_eq!(timers.tick(1_000_000), []);
    assert_eq!(timers.signal_empty(1_000_000), None);
}

#[test]
fn playing_before_the_idle_timeout_keeps_the_session() {
    let mut timers = Timers::start(EPOCH, 0, 45_000);
    assert_eq!(run(&mut timers, 44_999, Occupied), []);
    timers.playing(44_999, true);
    assert_eq!(run(&mut timers, 1_000_000, Occupied), []);
    assert!(timers.next_wake().is_some());
}
