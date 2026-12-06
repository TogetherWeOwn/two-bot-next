//! HOME-REST-BLOCKED-ATTR: the website jobs at production cadences share one
//! token-wide send lane (counter 60 s, rank 600 s, scheduled-events 600 s).
//! Prod 47d101ffa blocked 31 of 417 admissions in a 4.8 h window. This model
//! replays every deadline of that window through a single fail-closed lane:
//! an arrival that finds the lane held is blocked (counted) and retries after
//! the executor's backoff, so blocked claims are never dropped or admitted early.

use super::*;
use std::{cmp::Reverse, collections::BinaryHeap};

const WINDOW_MS: u64 = 4 * 3_600_000 + 48 * 60_000;
/// One admitted GET holds the lane: claim commit, wire exchange, completion.
const HOLD_MS: u64 = 300;
const PACE_MS: u64 = 110;
const RETRY_MS: u64 = 500;
/// Sequential requests per tick. Rank reuses the counter roster, so it only
/// reads the guild object; the counter scans two member pages.
fn chain(kind: Kind) -> u8 {
    match kind {
        Kind::Counter => 2,
        Kind::Rank | Kind::Events => 1,
    }
}

/// `(blocked, admission decisions)` over the window.
fn simulate(schedules: [(Kind, Duration, Duration); 3]) -> (u64, u64) {
    let mut queue = BinaryHeap::new();
    let mut seq = 0_u64;
    for (kind, cadence, offset) in schedules {
        let mut at = offset.as_millis() as u64;
        while at < WINDOW_MS {
            queue.push(Reverse((at, seq, chain(kind))));
            seq += 1;
            at += cadence.as_millis() as u64;
        }
    }
    let (mut busy_until, mut blocked, mut decisions) = (0, 0, 0);
    while let Some(Reverse((at, _, left))) = queue.pop() {
        decisions += 1;
        seq += 1;
        if at < busy_until {
            blocked += 1;
            queue.push(Reverse((at + RETRY_MS, seq, left)));
            continue;
        }
        busy_until = at + HOLD_MS;
        if left > 1 {
            queue.push(Reverse((busy_until + PACE_MS, seq, left - 1)));
        }
    }
    (blocked, decisions)
}

/// The schedule before this change: events drew its own start in the same 5 s
/// window as the counter.
fn legacy_schedules(roster: u64, events: u64) -> [(Kind, Duration, Duration); 3] {
    let [counter, rank, (kind, cadence, _)] = website_tick_schedules(roster);
    [
        counter,
        rank,
        (kind, cadence, jobs::startup_jitter(cadence, events)),
    ]
}

/// At most 4 blocked per 417 decisions.
fn within_budget((blocked, decisions): (u64, u64)) -> bool {
    blocked * 417 <= 4 * decisions
}

#[test]
fn events_phase_never_overlaps_counter_or_rank_lane_windows() {
    for roster in (0..=4_000).step_by(7) {
        let sim = simulate(website_tick_schedules(roster));
        assert_eq!(
            sim.0, 0,
            "phase sample {roster} blocked {} of {}",
            sim.0, sim.1
        );
        assert!(within_budget(sim));
    }
}

#[test]
fn legacy_independent_phases_overlap_at_every_tenth_minute() {
    // Events drawn onto the counter's own start: the 10-minute GET collides on
    // every one of its 29 deadlines, the failure shape seen in production.
    let sim = simulate(legacy_schedules(0, 0));
    assert!(
        sim.0 >= 28,
        "legacy overlap vanished from the model: {sim:?}"
    );
    assert!(!within_budget(sim));
    let over = (0..=4_000)
        .step_by(100)
        .flat_map(|roster| (0..=5_000).step_by(100).map(move |e| (roster, e)))
        .filter(|&(roster, events)| !within_budget(simulate(legacy_schedules(roster, events))))
        .count();
    assert!(over > 0, "legacy draws never exceed the 1% budget");
}
