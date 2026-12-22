//! Audit mirror hourly recheck bounded-skip acceptance (TOG-12873).
//!
//! Tests-only slice against the public `audit_mirror` API
//! (`mirror_recheck_due`, `MirrorRecheckSkip`, `MIRROR_RECHECK_INTERVAL_MS`);
//! no REST, timers, SQL, or `audit_runtime` changes. Pins the house
//! bounded-skip pattern (TOG-12700 precedent): a not-due, malformed, or
//! failed recheck keeps the last good state, and only a good response replaces
//! it. The TOG-12240 runtime consumes this helper when it merges.

use two_bot_core::audit_mirror::{
    mirror_recheck_due, MirrorMessage, MirrorRecheckSkip, MIRROR_RECHECK_INTERVAL_MS,
};

const BOT: &str = "999";
const ENTRY: &str = "18446744073709551615";

fn message(id: &str) -> MirrorMessage {
    MirrorMessage {
        id: id.to_owned(),
        author_id: BOT.to_owned(),
        content: format!("audit-event:{ENTRY}; · something happened"),
    }
}

fn last_good_snapshot() -> Vec<MirrorMessage> {
    vec![message("300"), message("250")]
}

/// One history entry must carry identity (non-empty id, author, content); one
/// malformed row rejects the whole page, mirroring the `normalize_events`
/// whole-snapshot rejection in the scheduled-events precedent.
fn validate_page(page: &[MirrorMessage]) -> Option<Vec<MirrorMessage>> {
    if page.iter().all(|entry| {
        !entry.id.is_empty() && !entry.author_id.is_empty() && !entry.content.is_empty()
    }) {
        Some(page.to_vec())
    } else {
        None
    }
}

/// Scripted recheck tick mirroring the runtime recipe (due-gate → fetch →
/// validate → swap): only a good response replaces the snapshot and advances
/// the cursor. `Err` models a transport failure; `Ok` with an unvalidatable
/// page models a malformed response body.
fn apply_recheck(
    snapshot: &mut Vec<MirrorMessage>,
    last_recheck_ms: u64,
    now_ms: u64,
    fetch: Result<&[MirrorMessage], ()>,
) -> (Option<MirrorRecheckSkip>, u64) {
    if !mirror_recheck_due(last_recheck_ms, now_ms) {
        return (Some(MirrorRecheckSkip::NotDue), last_recheck_ms);
    }
    let payload = match fetch {
        Ok(payload) => payload,
        Err(()) => return (Some(MirrorRecheckSkip::DiscordReadFailed), last_recheck_ms),
    };
    match validate_page(payload) {
        Some(messages) => {
            *snapshot = messages;
            (None, now_ms)
        }
        None => (Some(MirrorRecheckSkip::InvalidResponse), last_recheck_ms),
    }
}

#[test]
fn malformed_row_is_invalid_response_and_keeps_last_good_snapshot() {
    let last = 1_000_000u64;
    let now = last + MIRROR_RECHECK_INTERVAL_MS;
    let malformed = vec![
        message("400"),
        MirrorMessage {
            id: String::new(),
            author_id: BOT.to_owned(),
            content: "audit-event:broken; · x".to_owned(),
        },
    ];
    assert!(
        validate_page(&malformed).is_none(),
        "one malformed row rejects the page"
    );
    let mut snapshot = last_good_snapshot();
    let (skip, cursor) = apply_recheck(&mut snapshot, last, now, Ok(&malformed));
    assert_eq!(skip, Some(MirrorRecheckSkip::InvalidResponse));
    assert_eq!(cursor, last);
    assert_eq!(
        snapshot,
        last_good_snapshot(),
        "malformed reads never publish, not even an empty snapshot"
    );
}
