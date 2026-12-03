use music_core::occupancy::{self, End, Presence, Request};
use music_core::timers::{Action, Timers, IDLE_TIMEOUT, KEEPALIVE};
use Action::{Idle, Keepalive, Occupancy};
use Presence::{Empty, Occupied, Unverifiable};

const EPOCH: u64 = 3;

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
fn keepalives_fill_only_the_silence() {
    let mut timers = Timers::start(EPOCH, 0, IDLE_TIMEOUT);
    assert_eq!(timers.next_wake(), Some(KEEPALIVE));
    assert_eq!(timers.tick(1_999), []);
    assert_eq!(timers.tick(2_000), [Keepalive]);
    assert_eq!(timers.next_wake(), Some(4_000));
    // A late timer sends one keepalive and restarts the silence clock from it.
    assert_eq!(timers.tick(9_000), [Keepalive]);
    assert_eq!(timers.next_wake(), Some(11_000));
    timers.playing(9_000, true);
    for now in (9_020..=20_000).step_by(20) {
        timers.sent(now);
    }
    assert_eq!(timers.tick(21_999), []);
    assert_eq!(timers.next_wake(), Some(22_000));
    // A reconcile due with a keepalive comes after it.
    assert_eq!(timers.tick(30_000), [Keepalive, check(1)]);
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

#[test]
fn an_occupancy_ending_stops_every_timer() {
    for (presence, expected) in [
        (
            Unverifiable,
            vec![(120_000, Occupancy(occupancy::Action::End(End::Unverified)))],
        ),
        (
            Empty,
            vec![
                (30_000, Occupancy(occupancy::Action::Hold)),
                (60_000, Occupancy(occupancy::Action::End(End::Empty))),
            ],
        ),
    ] {
        let mut timers = Timers::start(EPOCH, 0, IDLE_TIMEOUT);
        timers.playing(0, true);
        assert_eq!(run(&mut timers, 1_000_000, presence), expected);
        assert_eq!(timers.next_wake(), None);
        assert_eq!(timers.tick(1_000_000), []);
    }
}

#[test]
fn a_signal_after_the_idle_end_is_ignored() {
    let mut timers = Timers::start(EPOCH, 0, 1_000);
    assert_eq!(timers.tick(1_000), [Idle]);
    let request = Request {
        epoch: EPOCH,
        number: 1,
    };
    assert_eq!(timers.answer(1_000, request, Empty), None);
}

#[test]
fn playback_after_the_idle_deadline_still_leaves() {
    let mut timers = Timers::start(EPOCH, 0, 45_000);
    // The idle wake is late, and playback starts before it runs.
    timers.playing(46_000, true);
    assert_eq!(timers.tick(46_000), [Idle]);
    let mut timers = Timers::start(EPOCH, 0, 45_000);
    timers.playing(44_999, true);
    assert_eq!(timers.tick(46_000), [Keepalive, check(1)]);
}

#[test]
fn an_ending_due_with_a_keepalive_is_returned_alone() {
    let mut timers = Timers::start(EPOCH, 0, IDLE_TIMEOUT);
    timers.playing(0, true);
    assert_eq!(run(&mut timers, 119_999, Unverifiable), []);
    assert_eq!(timers.next_wake(), Some(120_000));
    assert_eq!(
        timers.tick(120_000),
        [Occupancy(occupancy::Action::End(End::Unverified))]
    );
}
