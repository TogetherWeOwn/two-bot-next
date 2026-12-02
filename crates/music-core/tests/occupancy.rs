use music_core::occupancy::{
    classify, Action, End, Keep, Keepalive, Occupancy, Presence, GRACE, RECONCILE, UNVERIFIED_LIMIT,
};
use Presence::{Empty, Occupied, Unverifiable};

const IDLE: u64 = 300_000;

fn held(now: u64) -> Occupancy {
    let mut occupancy = Occupancy::start(0, IDLE);
    assert_eq!(occupancy.signal_empty(now), Some(Action::Check(1)));
    assert_eq!(occupancy.answer(now, 1, Empty), Some(Action::Hold));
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
        assert_eq!(classify(complete, continuous, bots.into_iter()), expected);
    }
}

#[test]
fn signal_pauses_then_the_final_check_ends_the_session() {
    let mut occupancy = held(5_000);
    assert_eq!(occupancy.next_wake(), Some(5_000 + GRACE));
    assert_eq!(occupancy.signal_empty(6_000), None);
    assert_eq!(occupancy.tick(5_000 + GRACE - 1), None);
    assert_eq!(occupancy.tick(5_000 + GRACE), Some(Action::Check(2)));
    assert_eq!(
        occupancy.answer(36_000, 2, Empty),
        Some(Action::End(End::Empty))
    );
    assert_eq!(occupancy.next_wake(), None);
    assert_eq!(occupancy.tick(1_000_000), None);
    assert_eq!(occupancy.signal_empty(1_000_000), None);
}

#[test]
fn a_lost_signal_is_caught_by_reconciliation() {
    let mut occupancy = Occupancy::start(0, IDLE);
    assert_eq!(occupancy.next_wake(), Some(RECONCILE));
    assert_eq!(occupancy.tick(RECONCILE - 1), None);
    assert_eq!(occupancy.tick(RECONCILE), Some(Action::Check(1)));
    assert_eq!(occupancy.answer(RECONCILE, 1, Occupied), None);
    assert_eq!(occupancy.tick(2 * RECONCILE), Some(Action::Check(2)));
    assert_eq!(
        occupancy.answer(2 * RECONCILE, 2, Empty),
        Some(Action::Hold)
    );
    let deadline = 2 * RECONCILE + GRACE;
    assert_eq!(occupancy.tick(deadline), Some(Action::Check(3)));
    assert_eq!(
        occupancy.answer(deadline, 3, Empty),
        Some(Action::End(End::Empty))
    );
}

#[test]
fn a_human_rejoining_during_the_grace_cancels_teardown() {
    let mut occupancy = held(0);
    assert_eq!(occupancy.tick(GRACE), Some(Action::Check(2)));
    assert_eq!(
        occupancy.answer(GRACE + 50, 2, Occupied),
        Some(Action::Release)
    );
    assert_eq!(occupancy.next_wake(), Some(GRACE + RECONCILE));
    assert_eq!(occupancy.tick(GRACE + RECONCILE), Some(Action::Check(3)));
    assert_eq!(occupancy.answer(GRACE + RECONCILE, 3, Occupied), None);
    // A later empty channel starts a fresh grace.
    assert_eq!(occupancy.signal_empty(70_000), Some(Action::Check(4)));
    assert_eq!(occupancy.answer(70_000, 4, Empty), Some(Action::Hold));
}

#[test]
fn an_unverifiable_final_check_ends_the_session() {
    let mut occupancy = held(0);
    assert_eq!(occupancy.tick(GRACE), Some(Action::Check(2)));
    assert_eq!(
        occupancy.answer(GRACE, 2, Unverifiable),
        Some(Action::End(End::Unverified))
    );
}

#[test]
fn an_incomplete_snapshot_ends_the_session_after_two_minutes() {
    let mut occupancy = Occupancy::start(0, IDLE);
    for (round, now) in [RECONCILE, 2 * RECONCILE, 3 * RECONCILE]
        .into_iter()
        .enumerate()
    {
        let request = round as u64 + 1;
        assert_eq!(occupancy.tick(now), Some(Action::Check(request)));
        assert_eq!(occupancy.answer(now, request, Unverifiable), None);
    }
    assert_eq!(occupancy.next_wake(), Some(UNVERIFIED_LIMIT));
    assert_eq!(
        occupancy.tick(UNVERIFIED_LIMIT),
        Some(Action::End(End::Unverified))
    );
}

#[test]
fn authority_dates_from_when_the_check_was_sent() {
    let mut occupancy = Occupancy::start(0, IDLE);
    assert_eq!(occupancy.tick(RECONCILE), Some(Action::Check(1)));
    // The answer arrives late, so it proves presence only at the time it was asked.
    assert_eq!(occupancy.answer(100_000, 1, Occupied), None);
    assert_eq!(
        occupancy.tick(RECONCILE + UNVERIFIED_LIMIT - 1),
        Some(Action::Check(2))
    );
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
    let mut occupancy = Occupancy::start(0, IDLE);
    assert_eq!(occupancy.answer(0, 1, Empty), None);
    assert_eq!(occupancy.tick(RECONCILE), Some(Action::Check(1)));
    assert_eq!(
        occupancy.signal_empty(RECONCILE + 1),
        Some(Action::Check(2))
    );
    assert_eq!(occupancy.answer(RECONCILE + 2, 1, Empty), None);
    assert_eq!(occupancy.answer(RECONCILE + 2, 2, Occupied), None);
    assert_eq!(occupancy.answer(RECONCILE + 3, 2, Empty), None);
    let mut ended = held(0);
    assert_eq!(
        ended.tick(UNVERIFIED_LIMIT),
        Some(Action::End(End::Unverified))
    );
    assert_eq!(ended.answer(UNVERIFIED_LIMIT, 2, Occupied), None);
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
            (Occupancy::start(0, IDLE), RECONCILE)
        };
        let Some(Action::Check(request)) = occupancy.tick(now) else {
            panic!("no check at {now}");
        };
        assert_eq!(occupancy.answer(now, request, presence), expected);
    }
}

#[test]
fn an_idle_queue_leaves_after_the_timeout() {
    let mut occupancy = Occupancy::start(0, 45_000);
    occupancy.set_idle(10_000, true);
    occupancy.set_idle(20_000, true);
    assert_eq!(occupancy.next_wake(), Some(RECONCILE));
    assert_eq!(occupancy.tick(RECONCILE), Some(Action::Check(1)));
    assert_eq!(occupancy.answer(RECONCILE, 1, Occupied), None);
    assert_eq!(occupancy.next_wake(), Some(55_000));
    occupancy.set_idle(50_000, false);
    occupancy.set_idle(52_000, true);
    assert_eq!(occupancy.tick(96_999), Some(Action::Check(2)));
    assert_eq!(occupancy.tick(97_000), Some(Action::End(End::Idle)));
}

#[test]
fn keepalive_covers_silence_and_flags_a_lapsed_mapping() {
    let mut keepalive = Keepalive::new(1_000);
    assert_eq!(keepalive.poll(1_500), Keep::Wait(3_000));
    assert_eq!(keepalive.poll(3_000), Keep::Send);
    keepalive.sent(3_000);
    keepalive.sent(2_000);
    assert_eq!(keepalive.poll(4_000), Keep::Wait(5_000));
    assert_eq!(keepalive.poll(9_000), Keep::Send);
    assert_eq!(keepalive.poll(9_001), Keep::Lapsed);
}
