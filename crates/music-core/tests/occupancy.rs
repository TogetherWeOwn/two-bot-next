use music_core::occupancy::{Action, EmptyMode, End, Occupancy, Presence, Request, RECONCILE};
use Event::*;
use Presence::{Empty, Occupied, Unverifiable};

const EPOCH: u64 = 7;
const NONE: Option<Action> = None;
const HOLD: Option<Action> = Some(Action::Hold);
const RELEASE: Option<Action> = Some(Action::Release);
const EMPTY: Option<Action> = Some(Action::End(End::Empty));
const UNVERIFIED: Option<Action> = Some(Action::End(End::Unverified));

fn req(number: u64) -> Request {
    Request {
        epoch: EPOCH,
        number,
    }
}

fn check(number: u64) -> Option<Action> {
    Some(Action::Check(req(number)))
}

#[derive(Clone, Copy)]
enum Event {
    Tick(u64),
    Signal(u64),
    Answer(u64, Request, Presence),
    Wake(Option<u64>),
}

fn run(steps: &[(Event, Option<Action>)]) {
    let mut occupancy = Occupancy::start(EPOCH, 0);
    for (step, (event, expected)) in steps.iter().enumerate() {
        let actual = match *event {
            Tick(now) => occupancy.tick(now),
            Signal(now) => occupancy.signal_empty(now),
            Answer(now, request, presence) => occupancy.answer(now, request, presence),
            Wake(at) => {
                assert_eq!(occupancy.next_wake(), at, "step {step}");
                continue;
            }
        };
        assert_eq!(actual, *expected, "step {step}");
    }
}

#[test]
fn a_lost_signal_is_caught_by_reconciliation() {
    run(&[
        (Tick(29_999), NONE),
        (Tick(30_000), check(1)),
        (Answer(30_000, req(1), Occupied), NONE),
        (Tick(60_000), check(2)),
        (Answer(60_000, req(2), Empty), HOLD),
        (Wake(Some(90_000)), NONE),
        (Tick(90_000), check(3)),
        (Answer(90_000, req(3), Empty), EMPTY),
        (Wake(None), NONE),
        (Tick(1_000_000), NONE),
        (Signal(1_000_000), NONE),
    ]);
}

#[test]
fn the_grace_keeps_the_reconcile_cadence_and_only_a_final_sample_releases() {
    let held = [
        (Signal(5_000), check(1)),
        (Answer(25_000, req(1), Empty), HOLD),
        (Wake(Some(30_000)), NONE),
        (Tick(30_000), check(2)),
    ];
    let endings: [&[_]; 3] = [
        &[
            (Signal(40_000), NONE),
            (Answer(41_000, req(2), Empty), NONE),
            (Wake(Some(55_000)), NONE),
            (Tick(55_000), check(3)),
            (Answer(56_000, req(3), Occupied), RELEASE),
            (Wake(Some(60_000)), NONE),
        ],
        &[
            (Answer(55_000, req(2), Occupied), NONE),
            (Tick(55_000), check(3)),
        ],
        &[
            (Tick(55_000), check(3)),
            (Answer(55_000, req(2), Occupied), NONE),
        ],
    ];
    for ending in endings {
        run(&[&held[..], ending].concat());
    }
}

#[test]
fn a_final_check_started_by_a_signal_serves_the_reconcile() {
    run(&[
        (Signal(0), check(1)),
        (Answer(0, req(1), Empty), HOLD),
        (Signal(30_000), check(2)),
        (Tick(30_000), NONE),
        (Answer(30_500, req(2), Empty), EMPTY),
    ]);
}

#[test]
fn a_human_rejoining_during_the_grace_cancels_teardown() {
    run(&[
        (Signal(0), check(1)),
        (Answer(0, req(1), Empty), HOLD),
        (Tick(30_000), check(2)),
        (Answer(30_050, req(2), Occupied), RELEASE),
        (Wake(Some(60_000)), NONE),
    ]);
}

#[test]
fn pause_mode_parks_after_grace_and_reconciles_until_a_human_returns() {
    let mut room = Occupancy::start(EPOCH, 0);
    room.set_empty_mode(EmptyMode::Pause);
    assert_eq!(room.signal_empty(0), check(1));
    assert_eq!(room.answer(0, req(1), Empty), HOLD);
    assert_eq!(room.tick(29_999), NONE);
    assert_eq!(room.tick(30_000), check(2));
    assert_eq!(room.answer(30_000, req(2), Empty), Some(Action::Park));
    assert_eq!(room.tick(60_000), check(3));
    assert_eq!(room.answer(60_000, req(3), Empty), NONE);
    assert_eq!(room.tick(90_000), check(4));
    assert_eq!(room.answer(90_000, req(4), Occupied), RELEASE);
    assert_eq!(room.tick(120_000), check(5));
    room.set_empty_mode(EmptyMode::Play);
    assert_eq!(room.answer(120_000, req(5), Empty), NONE);
    assert_eq!(room.tick(240_000), UNVERIFIED);
}

#[test]
fn disabling_247_ends_an_empty_parked_session() {
    let mut room = Occupancy::start(EPOCH, 0);
    room.set_empty_mode(EmptyMode::Pause);
    assert_eq!(room.signal_empty(0), check(1));
    assert_eq!(room.answer(0, req(1), Empty), HOLD);
    assert_eq!(room.tick(30_000), check(2));
    assert_eq!(room.answer(30_000, req(2), Empty), Some(Action::Park));
    room.set_empty_mode(EmptyMode::Leave);
    assert_eq!(room.tick(60_000), check(3));
    assert_eq!(room.answer(60_000, req(3), Empty), EMPTY);
}

#[test]
fn an_occupied_sample_older_than_a_signal_is_checked_again() {
    run(&[
        (Signal(0), check(1)),
        (Answer(0, req(1), Empty), HOLD),
        (Tick(30_000), check(2)),
        (Signal(30_000), NONE),
        (Answer(32_000, req(2), Occupied), check(3)),
        // Churn can't hold the final check open past its fixed deadline.
        (Signal(32_500), NONE),
        (Answer(33_000, req(3), Occupied), check(4)),
        (Tick(60_000), UNVERIFIED),
    ]);
    run(&[
        (Signal(10_000), check(1)),
        (Signal(11_000), NONE),
        (Answer(12_000, req(1), Occupied), check(2)),
        (Answer(13_000, req(2), Occupied), NONE),
        (Wake(Some(30_000)), NONE),
    ]);
}

#[test]
fn an_unanswered_final_check_ends_at_its_deadline_in_any_order() {
    let held = [
        (Signal(0), check(1)),
        (Answer(0, req(1), Empty), HOLD),
        (Tick(30_000), check(2)),
        (Wake(Some(60_000)), NONE),
    ];
    for last in [Tick(60_000), Answer(60_000, req(2), Occupied)] {
        run(&[&held[..], &[(last, UNVERIFIED)]].concat());
    }
}

#[test]
fn two_minutes_without_authority_ends_the_session_in_any_order() {
    let unverified = [
        (Tick(30_000), check(1)),
        (Answer(30_000, req(1), Unverifiable), NONE),
        (Tick(60_000), check(2)),
        (Tick(90_000), check(3)),
        (Wake(Some(120_000)), NONE),
    ];
    for last in [
        Answer(120_000, req(3), Occupied),
        Tick(120_000),
        Signal(120_000),
    ] {
        run(&[&unverified[..], &[(last, UNVERIFIED)]].concat());
    }
    // Authority dates from when the check was sent, not when the answer arrived.
    run(&[
        (Tick(30_000), check(1)),
        (Answer(100_000, req(1), Occupied), NONE),
        (Tick(149_999), check(2)),
        (Tick(150_000), UNVERIFIED),
    ]);
}

#[test]
fn a_late_timer_keeps_the_reconcile_on_its_fixed_slots() {
    run(&[
        (Tick(35_000), check(1)),
        (Answer(35_000, req(1), Occupied), NONE),
        (Wake(Some(60_000)), NONE),
        (Tick(60_000), check(2)),
        (Answer(60_000, req(2), Occupied), NONE),
        // Two slots missed: the next one is still on the 30 s grid.
        (Tick(121_000), check(3)),
        (Wake(Some(150_000)), NONE),
    ]);
    // A request still in flight at a slot is replaced once it has had a full interval.
    run(&[
        (Tick(35_000), check(1)),
        (Tick(60_000), NONE),
        (Wake(Some(65_000)), NONE),
        (Tick(65_000), check(2)),
        (Wake(Some(90_000)), NONE),
        (Answer(65_000, req(2), Occupied), NONE),
        (Tick(90_000), check(3)),
    ]);
    // The slot arithmetic saturates at the end of the clock.
    let mut late = Occupancy::start(EPOCH, u64::MAX - RECONCILE - 1);
    assert_eq!(late.tick(u64::MAX - 1), check(1));
    assert_eq!(late.next_wake(), Some(u64::MAX));
}

#[test]
fn stale_and_unknown_answers_are_ignored() {
    let other_session = Request {
        epoch: EPOCH - 1,
        number: 1,
    };
    run(&[
        (Answer(0, req(1), Empty), NONE),
        (Tick(30_000), check(1)),
        (Answer(30_000, other_session, Empty), NONE),
        (Answer(30_000, req(2), Empty), NONE),
        (Answer(30_000, req(1), Occupied), NONE),
        (Answer(30_000, req(1), Empty), NONE),
    ]);
}

#[test]
fn every_answer_in_every_state() {
    let held = [(Signal(0), check(1)), (Answer(0, req(1), Empty), HOLD)];
    let cases = [
        (false, Occupied, NONE),
        (false, Empty, HOLD),
        (false, Unverifiable, NONE),
        (true, Occupied, RELEASE),
        (true, Empty, EMPTY),
        (true, Unverifiable, UNVERIFIED),
    ];
    for (hold, presence, expected) in cases {
        let (prefix, number) = if hold { (&held[..], 2) } else { (&[][..], 1) };
        let answer = Answer(30_000, req(number), presence);
        run(&[prefix, &[(Tick(30_000), check(number)), (answer, expected)]].concat());
    }
}
