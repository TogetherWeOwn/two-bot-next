//! Acceptance: `UserSlot` releases on a poisoned lock instead of panicking.
//!
//! Contract under test: dropping a slot whose counts mutex is poisoned
//! releases the held count (and preserves unrelated members) instead of
//! panicking inside `drop`, and emits the fixed-vocabulary
//! `two_bot_drop_poison_total{guard="user_slot"}` counter. The healthy drop
//! keeps its exact behavior.
//!
//! RED on unfixed code: the poisoned drop panics (caught, never aborting the
//! runner), the counter series does not render, and the Drop-body scan in
//! `command_runtime_poison_acceptance` flags this guard. GREEN on a correct
//! implementation: all three tests pass.
//!
//! Poison uses the in-repo holder idiom (eventsub snapshot precedent): panic
//! while holding the lock inside `catch_unwind`. A second live slot is
//! deliberately forgotten before asserting, so an unfixed second panic during
//! unwinding cannot abort the suite runner.
#![cfg(test)]

use std::sync::Mutex;

use super::UserSlots;

const HOLDER: u64 = 7;
const OTHER: u64 = 8;

/// Poison `mutex` via a caught holder panic. The panic never escapes: the
/// runner only sees the poisoned lock.
fn poison<T>(mutex: &Mutex<T>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = mutex.lock().expect("holder takes the healthy lock");
        std::panic::panic_any("poison the slot lock");
    }));
    assert!(mutex.is_poisoned(), "holder must leave the lock poisoned");
}

#[test]
fn poisoned_slot_drop_releases_instead_of_panicking() {
    let slots = UserSlots::default();
    let slot = slots.acquire(HOLDER).expect("slot under test");
    let other = slots.acquire(OTHER).expect("unrelated slot");
    poison(&slots.0);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(slot)));
    // `other` must never drop while the lock is poisoned: on unfixed code a
    // second panic during this assertion's unwinding would abort the runner.
    std::mem::forget(other);
    assert!(
        outcome.is_ok(),
        "poisoned UserSlot drop must release, not panic"
    );
    let counts = slots
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        counts.get(&HOLDER).is_none(),
        "poisoned drop still releases the held count"
    );
    assert_eq!(
        counts.get(&OTHER),
        Some(&1),
        "poisoned drop preserves unrelated members"
    );
}
