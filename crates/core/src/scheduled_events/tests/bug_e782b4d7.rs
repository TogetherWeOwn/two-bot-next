use super::{normalize_events, raw, RawScheduledEvent};

const START: &str = "2026-09-06T18:00:00.000500Z";

fn snapshot(end: &str) -> [RawScheduledEvent; 2] {
    let event = |id, name| RawScheduledEvent {
        channel_id: Some("4000".into()),
        ..raw(id, name, START, 1)
    };
    [
        event("3000", "Games night"),
        RawScheduledEvent {
            scheduled_end_time: Some(end.into()),
            ..event("3001", "Raid")
        },
    ]
}

#[test]
fn control_accepts_equal_times_and_rejects_an_end_one_millisecond_earlier() {
    let events = normalize_events(&snapshot(START)).expect("equal end is valid");
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].ends_at.as_deref(),
        Some("2026-09-06T18:00:00.000Z")
    );
    assert_eq!(
        normalize_events(&snapshot("2026-09-06T17:59:59.999500Z")),
        None
    );
}

/// bug e782b4d7: An earlier end in the same millisecond must reject the entire snapshot.
#[test]
fn bug_e782b4d7_rejects_the_snapshot_when_an_event_ends_early_in_the_same_millisecond() {
    let response = snapshot("2026-09-06T18:00:00.000000Z");
    assert_eq!(normalize_events(&response), None, "bug e782b4d7");
}
