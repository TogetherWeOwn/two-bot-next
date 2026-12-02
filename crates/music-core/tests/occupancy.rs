use music_core::occupancy::{
    classify, Action, End, Occupancy, Presence, Request, GRACE, RECONCILE, UNVERIFIED_LIMIT,
};
use Presence::{Empty, Occupied, Unverifiable};

const IDLE: u64 = 300_000;
const EPOCH: u64 = 7;

fn req(number: u64) -> Request {
    Request {
        epoch: EPOCH,
        number,
    }
}

fn check(number: u64) -> Option<Action> {
    Some(Action::Check(req(number)))
}

fn held(now: u64) -> Occupancy {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(occupancy.signal_empty(now), check(1));
    assert_eq!(occupancy.answer(now, req(1), Empty), Some(Action::Hold));
    occupancy
}

#[test]
fn classify_counts_only_humans_in_an_authoritative_cache() {
    let cases = [
        (true, true, vec![], Empty),
        (true, true, vec![true, true], Empty),
        (true, true, vec![true, false], Occupied),
        (false, true, vec![false], Unverifiable),
        (true, false, vec![false], Unverifiable),
        (false, false, vec![], Unverifiable),
    ];
    for (complete, continuous, bots, expected) in cases {
        assert_eq!(classify(complete, continuous, &bots), expected);
    }
}

#[test]
fn signal_pauses_then_the_final_check_ends_the_session() {
    let mut occupancy = held(5_000);
    assert_eq!(occupancy.next_wake(), Some(5_000 + GRACE));
    assert_eq!(occupancy.signal_empty(6_000), None);
    assert_eq!(occupancy.tick(5_000 + GRACE - 1), None);
    assert_eq!(occupancy.tick(5_000 + GRACE), check(2));
    assert_eq!(
        occupancy.answer(36_000, req(2), Empty),
        Some(Action::End(End::Empty))
    );
    assert_eq!(occupancy.next_wake(), None);
    assert_eq!(occupancy.tick(1_000_000), None);
    assert_eq!(occupancy.signal_empty(1_000_000), None);
}

#[test]
fn a_lost_signal_is_caught_by_reconciliation() {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(occupancy.next_wake(), Some(RECONCILE));
    assert_eq!(occupancy.tick(RECONCILE - 1), None);
    assert_eq!(occupancy.tick(RECONCILE), check(1));
    assert_eq!(occupancy.answer(RECONCILE, req(1), Occupied), None);
    assert_eq!(occupancy.tick(2 * RECONCILE), check(2));
    assert_eq!(
        occupancy.answer(2 * RECONCILE, req(2), Empty),
        Some(Action::Hold)
    );
    let deadline = 2 * RECONCILE + GRACE;
    assert_eq!(occupancy.tick(deadline), check(3));
    assert_eq!(
        occupancy.answer(deadline, req(3), Empty),
        Some(Action::End(End::Empty))
    );
}

#[test]
fn a_human_rejoining_during_the_grace_cancels_teardown() {
    let mut occupancy = held(0);
    assert_eq!(occupancy.tick(GRACE), check(2));
    assert_eq!(
        occupancy.answer(GRACE + 50, req(2), Occupied),
        Some(Action::Release)
    );
    assert_eq!(occupancy.next_wake(), Some(GRACE + RECONCILE));
    assert_eq!(occupancy.tick(GRACE + RECONCILE), check(3));
    assert_eq!(occupancy.answer(GRACE + RECONCILE, req(3), Occupied), None);
}

#[test]
fn authority_dates_from_when_the_check_was_sent() {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(occupancy.tick(RECONCILE), check(1));
    // The answer arrives late, so it proves presence only at the time it was asked.
    assert_eq!(occupancy.answer(100_000, req(1), Occupied), None);
    assert_eq!(occupancy.tick(RECONCILE + UNVERIFIED_LIMIT - 1), check(2));
    assert_eq!(
        occupancy.tick(RECONCILE + UNVERIFIED_LIMIT),
        Some(Action::End(End::Unverified))
    );
}

#[test]
fn an_unanswered_check_ends_the_session_after_two_minutes() {
    let mut occupancy = held(10_000);
    let mut checks = 0;
    let mut now;
    let end = loop {
        now = occupancy.next_wake().unwrap();
        match occupancy.tick(now) {
            Some(Action::Check(_)) => checks += 1,
            other => break other,
        }
    };
    assert_eq!(end, Some(Action::End(End::Unverified)));
    assert_eq!((now, checks), (10_000 + UNVERIFIED_LIMIT, 3));
}

#[test]
fn stale_and_unknown_answers_are_ignored() {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(occupancy.answer(0, req(1), Empty), None);
    assert_eq!(occupancy.tick(RECONCILE), check(1));
    let other_session = Request {
        epoch: EPOCH - 1,
        number: 1,
    };
    assert_eq!(occupancy.answer(RECONCILE, other_session, Empty), None);
    assert_eq!(occupancy.answer(RECONCILE, req(2), Empty), None);
    assert_eq!(occupancy.answer(RECONCILE, req(1), Occupied), None);
    assert_eq!(occupancy.answer(RECONCILE, req(1), Empty), None);
    let mut ended = held(0);
    assert_eq!(
        ended.tick(UNVERIFIED_LIMIT),
        Some(Action::End(End::Unverified))
    );
    assert_eq!(ended.answer(UNVERIFIED_LIMIT, req(2), Occupied), None);
}

#[test]
fn signals_wait_for_the_check_in_flight_and_keep_the_reconcile_cadence() {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(occupancy.signal_empty(10_000), check(1));
    assert_eq!(occupancy.signal_empty(11_000), None);
    assert_eq!(occupancy.answer(12_000, req(1), Occupied), None);
    assert_eq!(occupancy.next_wake(), Some(RECONCILE));
    // A reconcile replaces a check that never came back.
    assert_eq!(occupancy.signal_empty(13_000), check(2));
    assert_eq!(occupancy.tick(RECONCILE), check(3));
    assert_eq!(occupancy.answer(RECONCILE, req(2), Empty), None);
    assert_eq!(
        occupancy.answer(RECONCILE, req(3), Empty),
        Some(Action::Hold)
    );
}

#[test]
fn incomplete_snapshots_end_the_session_even_if_a_late_reply_arrives() {
    let mut occupancy = Occupancy::start(EPOCH, 0, IDLE);
    for (number, now) in [(1, RECONCILE), (2, 2 * RECONCILE), (3, 3 * RECONCILE)] {
        assert_eq!(occupancy.tick(now), check(number));
        if number < 3 {
            assert_eq!(occupancy.answer(now, req(number), Unverifiable), None);
        }
    }
    assert_eq!(
        occupancy.answer(UNVERIFIED_LIMIT, req(3), Occupied),
        Some(Action::End(End::Unverified))
    );
    let mut silent = Occupancy::start(EPOCH, 0, IDLE);
    assert_eq!(
        silent.signal_empty(UNVERIFIED_LIMIT),
        Some(Action::End(End::Unverified))
    );
}

#[test]
fn every_answer_in_every_state() {
    // A held session's only check is the final one at the grace deadline.
    let cases = [
        (false, Occupied, None),
        (false, Empty, Some(Action::Hold)),
        (false, Unverifiable, None),
        (true, Occupied, Some(Action::Release)),
        (true, Empty, Some(Action::End(End::Empty))),
        (true, Unverifiable, Some(Action::End(End::Unverified))),
    ];
    for (hold, presence, expected) in cases {
        let (mut occupancy, now) = if hold {
            (held(0), GRACE)
        } else {
            (Occupancy::start(EPOCH, 0, IDLE), RECONCILE)
        };
        let Some(Action::Check(request)) = occupancy.tick(now) else {
            panic!("no check at {now}");
        };
        assert_eq!(occupancy.answer(now, request, presence), expected);
    }
}

#[test]
fn an_idle_queue_leaves_after_the_timeout() {
    let mut occupancy = Occupancy::start(EPOCH, 0, 45_000);
    occupancy.set_idle(10_000, true);
    occupancy.set_idle(20_000, true);
    assert_eq!(occupancy.next_wake(), Some(RECONCILE));
    assert_eq!(occupancy.tick(RECONCILE), check(1));
    assert_eq!(occupancy.answer(RECONCILE, req(1), Occupied), None);
    assert_eq!(occupancy.next_wake(), Some(55_000));
    occupancy.set_idle(50_000, false);
    occupancy.set_idle(52_000, true);
    assert_eq!(occupancy.tick(96_999), check(2));
    assert_eq!(occupancy.tick(97_000), Some(Action::End(End::Idle)));
}
