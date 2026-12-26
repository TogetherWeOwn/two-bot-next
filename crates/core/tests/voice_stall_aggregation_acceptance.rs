//! Acceptance contract: a healthy guild actor must not hide another guild
//! actor's voice stall (paired test card for the "metrics: prevent healthy
//! guilds from hiding voice stalls" build slice). Test-first: this file is
//! compile-red until the Builder adds the per-actor aggregation seam below,
//! and the Builder must not need to edit it.
//!
//! Today `Metrics::set_voice_halted` / `Metrics::set_voice_queue` are
//! last-writer-wins (crates/core/src/metrics.rs) and every guild actor
//! publishes into those same fields every tick
//! (crates/bot/src/voice_rooms.rs), so an idle healthy guild overwrites a
//! halted guild's signal with zero between scrapes.
//!
//! Contract for `two_bot_core::metrics::Metrics` (instance-local; the
//! runtime wiring half is pinned in
//! `voice_stall_aggregation_wiring_acceptance.rs`):
//!
//! - `set_voice_actor_halted(actor, generation, halted)` records one guild
//!   actor's halt latch. `actor` is an opaque process-local key (the guild
//!   actor's identity); it is never rendered, labelled or persisted.
//! - `set_voice_actor_queue(actor, generation, urgent, deferred,
//!   oldest_age_secs)` records that actor's queued depth by lane plus its
//!   oldest pending age (0 when its queue is empty, as today).
//! - `remove_voice_actor(actor, generation)` retires that actor
//!   incarnation's contributions (actor shutdown / guild removal).
//! - `generation` is the actor incarnation: reports from a generation older
//!   than the one currently recorded for that actor are ignored, a report
//!   from a newer generation replaces the whole recorded contribution
//!   (replacement retires the old incarnation), and `remove_voice_actor`
//!   with an older generation must not erase a replacement's state.
//! - The existing public series keep their names and labels and become
//!   aggregates over the current actor set, recomputed from the recorded
//!   contributions (not sticky): `two_bot_voice_worker_halted` is 1 while
//!   ANY current actor is halted, `two_bot_voice_queue_pending{lane}` is
//!   the saturating sum per lane, and
//!   `two_bot_voice_queue_oldest_age_seconds` is the maximum reported age.
//!   Publication order never changes the result, and recovery or removal
//!   of one actor clears only that actor's contribution.
//! - Storage stays bounded by the live actor set: no member/guild/channel
//!   labels, no actor key in the exposition, no per-guild series.
//! - Neighbouring series are out of scope and unchanged: creator-map
//!   generation/age and the in-flight REST age keep rendering as before.

use two_bot_core::metrics::Metrics;

const ACTOR_A: u64 = 940_271_830_465_192_837;
const ACTOR_B: u64 = 812_556_409_173_828_461;
const GEN1: u64 = 1;
const GEN2: u64 = 2;

fn sample(metrics: &Metrics, prefix: &str) -> u64 {
    let text = metrics.render(None);
    let line = text
        .lines()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing sample {prefix} in:\n{text}"));
    line.rsplit_once(' ')
        .unwrap()
        .1
        .parse()
        .unwrap_or_else(|_| panic!("non-numeric sample: {line}"))
}

fn halted(metrics: &Metrics) -> u64 {
    sample(metrics, "two_bot_voice_worker_halted ")
}

fn pending(metrics: &Metrics, lane: &str) -> u64 {
    sample(
        metrics,
        &format!("two_bot_voice_queue_pending{{lane=\"{lane}\"}} "),
    )
}

fn oldest_age(metrics: &Metrics) -> u64 {
    sample(metrics, "two_bot_voice_queue_oldest_age_seconds ")
}

#[test]
fn voice_stall_agg_halt_is_any_actor_independent_of_publication_order() {
    // (A halted, B halted, aggregate, aggregate after A recovers).
    // These literal expectations cover the Boolean OR truth table.
    let cases = [
        (false, false, 0, 0),
        (false, true, 1, 1),
        (true, false, 1, 0),
        (true, true, 1, 1),
    ];
    for (a_halted, b_halted, expected, after_a_recovers) in cases {
        for reverse in [false, true] {
            let metrics = Metrics::default();
            let mut reports = [(ACTOR_A, a_halted), (ACTOR_B, b_halted)];
            if reverse {
                reports.reverse();
            }
            for (actor, is_halted) in reports {
                metrics.set_voice_actor_halted(actor, GEN1, is_halted);
            }
            assert_eq!(
                halted(&metrics),
                expected,
                "initial A={a_halted}, B={b_halted}, reverse={reverse}"
            );

            // Recovery clears only this actor, without requiring a new generation.
            metrics.set_voice_actor_halted(ACTOR_A, GEN1, false);
            assert_eq!(
                halted(&metrics),
                after_a_recovers,
                "A recovered; initial A={a_halted}, B={b_halted}, reverse={reverse}"
            );
            metrics.set_voice_actor_halted(ACTOR_B, GEN1, false);
            assert_eq!(
                halted(&metrics),
                0,
                "both recovered; initial A={a_halted}, B={b_halted}, reverse={reverse}"
            );
        }
    }
}

#[test]
fn voice_stall_agg_old_generation_cannot_touch_a_replacement_actor() {
    let metrics = Metrics::default();
    metrics.set_voice_actor_halted(ACTOR_A, GEN1, true);
    metrics.set_voice_actor_queue(ACTOR_A, GEN1, 3, 4, 90);
    metrics.set_voice_actor_queue(ACTOR_A, GEN2, 0, 0, 0);
    metrics.set_voice_actor_halted(ACTOR_A, GEN2, false);
    assert_eq!(halted(&metrics), 0);
    assert_eq!(pending(&metrics, "urgent"), 0);
    assert_eq!(oldest_age(&metrics), 0);

    metrics.set_voice_actor_halted(ACTOR_A, GEN1, true);
    metrics.set_voice_actor_queue(ACTOR_A, GEN1, 9, 9, 99);
    assert_eq!(halted(&metrics), 0, "stale generation resurrected a halt");
    assert_eq!(pending(&metrics, "urgent"), 0);
    assert_eq!(oldest_age(&metrics), 0);

    metrics.set_voice_actor_queue(ACTOR_A, GEN2, 1, 0, 5);
    metrics.remove_voice_actor(ACTOR_A, GEN1);
    assert_eq!(
        pending(&metrics, "urgent"),
        1,
        "old-generation removal erased the replacement"
    );
    assert_eq!(oldest_age(&metrics), 5);

    metrics.remove_voice_actor(ACTOR_A, GEN2);
    assert_eq!(pending(&metrics, "urgent"), 0);
    assert_eq!(oldest_age(&metrics), 0);
}
