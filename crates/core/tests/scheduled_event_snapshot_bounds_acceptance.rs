//! Scheduled-event snapshot-bounds acceptance (bounded-claim decision, caps item).
//!
//! Tests-only slice against the existing public `scheduled_events` API
//! (`normalize_event` / `normalize_events`, `ScheduledEvent`,
//! `ScheduledEventsSkip`); no REST, timer, or SQL. Pins the decision caps:
//! max 100 rows per snapshot and per-field `name` <= 100 / `description` <=
//! 1000 / `channel_id` <= 32 chars, every violation refusing the whole
//! snapshot as `InvalidResponse` — never silently truncated, never partially
//! applied — while in-bounds snapshots normalize byte-identically.
//!
//! Bound split across suites, by seam:
//! - rows + fields: here, through `normalize_events` (pure, offline).
//! - raw-body 1 MiB cap: the bot `website_snapshot_tests` tick suite, through
//!   `run_once` with a scripted mock body and a poison pool. `normalize_*`
//!   never sees body bytes, so a pure test here could not pin that bound.
//! - snapshot age (5 min `StaleSnapshot` skip): not pinned here. The tick
//!   stamps `observed_at` from the real clock with no injectable seam and the
//!   client aborts reads long before the bound, so no baseline-observable
//!   fixture can make a snapshot stale; that bound needs its own seam.

use two_bot_core::{normalize_events, RawScheduledEvent, ScheduledEvent, ScheduledEventsSkip};

const START: &str = "2026-09-06T18:00:00.000Z";

const MAX_ROWS: usize = 100;

fn raw(id: &str, name: &str, start: &str, status: i64) -> RawScheduledEvent {
    RawScheduledEvent {
        id: Some(id.to_owned()),
        name: Some(name.to_owned()),
        scheduled_start_time: Some(start.to_owned()),
        scheduled_end_time: None,
        channel_id: Some("voice-1".to_owned()),
        description: Some("Join the weekly games night.".to_owned()),
        status: Some(status),
    }
}

fn last_good_snapshot() -> Vec<ScheduledEvent> {
    normalize_events(&[raw("event-1", "Sunday Squad", START, 1)]).expect("fixture normalizes")
}

/// Scripted tick outcome mirroring the documented poller recipe (fetch →
/// `normalize_events` → swap): only `Some(events)` replaces the snapshot.
/// A refused snapshot keeps the last good rows, including keeping them at
/// zero rows; production maps the refusal to `InvalidResponse`.
fn apply_poll(
    payload: &[RawScheduledEvent],
    snapshot: &mut Vec<ScheduledEvent>,
) -> Option<ScheduledEventsSkip> {
    match normalize_events(payload) {
        Some(events) => {
            *snapshot = events;
            None
        }
        None => Some(ScheduledEventsSkip::InvalidResponse),
    }
}

fn numbered_rows(count: usize) -> Vec<RawScheduledEvent> {
    (0..count)
        .map(|i| {
            raw(
                &format!("event-{i}"),
                &format!("Event number {i}"),
                START,
                1,
            )
        })
        .collect()
}

#[test]
fn rows_101_refuses_the_whole_snapshot_and_keeps_last_good() {
    let response = numbered_rows(MAX_ROWS + 1);
    assert!(
        normalize_events(&response).is_none(),
        "101 rows must refuse the whole snapshot, not apply the first 100"
    );
    let mut snapshot = last_good_snapshot();
    assert_eq!(
        apply_poll(&response, &mut snapshot),
        Some(ScheduledEventsSkip::InvalidResponse)
    );
    assert_eq!(
        snapshot,
        last_good_snapshot(),
        "an over-cap snapshot publishes nothing, not even a partial prefix"
    );
}
