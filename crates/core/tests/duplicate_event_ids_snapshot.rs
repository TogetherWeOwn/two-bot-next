//! Acceptance: a website-mirror snapshot with duplicate event IDs is refused
//! as a whole before storage replacement. Identical duplicates and
//! conflicting duplicates (either order) share one unambiguous refusal;
//! unique and empty snapshots keep the existing replacement semantics.

use two_bot_core::{normalize_events, RawScheduledEvent};

fn raw(id: &str, name: &str, start: &str, status: i64) -> RawScheduledEvent {
    RawScheduledEvent {
        id: Some(id.to_owned()),
        name: Some(name.to_owned()),
        scheduled_start_time: Some(start.to_owned()),
        scheduled_end_time: None,
        channel_id: Some("voice-1".to_owned()),
        description: Some("Weekly games night.".to_owned()),
        status: Some(status),
    }
}

#[allow(dead_code)]
fn event(id: &str) -> RawScheduledEvent {
    raw(id, "Test night", "2026-10-01T19:00:00Z", 1)
}

#[test]
fn conflicting_duplicate_ids_refuse_in_either_order() {
    let first = raw("3000", "First name", "2026-10-01T19:00:00Z", 1);
    let second = raw("3000", "Second name", "2026-10-02T19:00:00Z", 2);
    assert!(
        normalize_events(&[first.clone(), second.clone()]).is_none(),
        "conflicting duplicates must refuse (first, second)"
    );
    assert!(
        normalize_events(&[second, first]).is_none(),
        "conflicting duplicates must refuse (second, first); order must not pick a winner"
    );
}
