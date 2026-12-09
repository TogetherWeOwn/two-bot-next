//! Hermetic acceptance cases against the public rename-coalescer core API.

use two_bot_core::voice_rename_coalescer::{QueueOutcome, RenameCoalescer, MAX_CHANNEL_NAME_CHARS};

// ---- should_rename ----

// ---- queue_rename ----

#[test]
fn second_update_overwrites_pending() {
    let mut coalescer = RenameCoalescer::new();
    coalescer.queue_rename(10, "Apex #1").unwrap();
    assert_eq!(
        coalescer.queue_rename(10, "Apex #2"),
        Ok(QueueOutcome::Coalesced {
            previous: "Apex #1".to_owned()
        })
    );
    assert_eq!(coalescer.pending(10), Some("Apex #2"));
    assert_eq!(coalescer.len(), 1);
}

// ---- backlog never blocks create/delete ----

// ---- take_pending / observe_current / clear ----

#[test]
fn observe_current_drops_a_matching_entry_and_keeps_a_stale_one() {
    let mut coalescer = RenameCoalescer::new();
    coalescer.queue_rename(10, "Apex #1").unwrap();
    // Rename already in effect (confirmed or made by hand): dropped.
    assert!(coalescer.observe_current(10, "Apex #1"));
    assert!(coalescer.is_empty());
    // Observing an empty slot drops nothing.
    assert!(!coalescer.observe_current(10, "Apex #1"));
    coalescer.queue_rename(10, "Apex #2").unwrap();
    // Current name differs: the pending rename is still needed.
    assert!(!coalescer.observe_current(10, "Apex #1"));
    assert_eq!(coalescer.pending(10), Some("Apex #2"));
    // Unknown channels never store anything.
    assert!(!coalescer.observe_current(99, "Anything"));
    assert_eq!(coalescer.pending_slots(), 1);
}

// ---- refusals ----

// ---- display pins ----

#[test]
fn refusals_leave_existing_entries_unchanged() {
    let mut coalescer = RenameCoalescer::new();
    coalescer.queue_rename(10, "Apex #1").unwrap();
    let before = coalescer.clone();
    let _ = coalescer.queue_rename(0, "x");
    let _ = coalescer.queue_rename(10, "");
    let _ = coalescer.queue_rename(10, &"y".repeat(MAX_CHANNEL_NAME_CHARS + 1));
    assert_eq!(coalescer, before);
}
