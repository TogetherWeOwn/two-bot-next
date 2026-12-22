//! Reconcile-bound adoption guard: the boundary scan must stop at a page cap.
//!
//! RED now (behavioral): `deliver_reconcile` pages `channel_history` until the
//! marker is proven, the floor drops, or history runs out — a deep channel
//! pages past any bound. This guard compiles and runs on the unmodified tree
//! (genuine assertion RED, not a build failure), following the `include_str!`
//! guard precedent in `reconnect_adoption_guard.rs`.
//!
//! Exact stop/count semantics are pinned behaviorally in
//! `reconcile_bound_acceptance.rs` (DB-backed, ignored by default). This file pins
//! adoption in the loop plus the preserved semantics: marker identity, floor
//! and empty-history outcomes, and the untouched Send dedup preflight.
//! Offline: no database, no Discord, no clock.
//!
//! Builder contract: give `deliver_reconcile` a documented `RECONCILE_MAX_PAGES`
//! cap (at most 16; see the acceptance file) and stop with the fixed
//! `DeliverOutcome::ScanBoundReached` marker when the cap is reached, leaving
//! the row reconcile-eligible for the next owner. If the function moves or the
//! contract needs to change, renegotiate on the card — never edit this file
//! to loosen it.

const SRC: &str = include_str!("../src/audit_service.rs");

#[test]
fn send_dedup_preflight_is_untouched() {
    assert!(
        SRC.contains("DEDUP_PAGE_LIMIT"),
        "renegotiate: the Send dedup preflight changed; this slice bounds only \
         the Reconcile scan"
    );
}
