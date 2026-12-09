//! Acceptance: an impossible cursor combination returns a typed error
//! instead of panicking.
//!
//! [`history_messages_path`] builds the paged path for
//! `GET /channels/{channel}/messages`. Discord admits exactly one cursor
//! shape per read (`before`, `after` or `around`), so passing two or more
//! cursors is a caller bug — but it must surface as a typed
//! [`BackfillHistoryError::Invalid`] the caller can handle, never as a panic
//! that takes down the catch-up task.
//!
//! Contract pinned here (the implementation must satisfy it without
//! editing this file):
//!
//! * `history_messages_path(channel_id, limit, before, after, around)`
//!   returns `Result<String, BackfillHistoryError>`.
//! * Zero or one cursor: `Ok(path)` byte-identical to the path the
//!   panic-era builder produced, including the 1-100 `limit` clamp and
//!   verbatim cursor/channel interpolation (no new validation).
//! * Two or three cursors: `Err(BackfillHistoryError::Invalid(reason))`
//!   where `reason` names the cursor problem; the call returns normally
//!   on every such combination, repeatably, with no panic.
//!
//! These tests are pure path-builder tests: no database, no network.

use two_bot_store::backfill_history::{history_messages_path, BackfillHistoryError};

/// Assert a multi-cursor call errs with the typed validation variant
/// (not `Db`, not a panic) and that the reason names the cursor problem.
fn assert_invalid_cursor_error(result: Result<String, BackfillHistoryError>) {
    match result {
        Ok(path) => panic!("expected typed cursor error, got Ok path: {path}"),
        Err(BackfillHistoryError::Invalid(reason)) => {
            assert!(
                reason.contains("cursor"),
                "error reason must name the cursor problem, got: {reason:?}"
            );
        }
        Err(BackfillHistoryError::Db(_)) => {
            panic!("expected Invalid cursor error, got Db error")
        }
    }
}

// --- Green paths: zero or one cursor, byte-identical to the old builder ---

// --- Red paths: every impossible combination errs, none panics ---

#[test]
fn before_and_after_cursor_combination_returns_typed_error() {
    assert_invalid_cursor_error(history_messages_path("123", 2, Some("1"), Some("2"), None));
}
