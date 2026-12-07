//! Acceptance: backfill failure lines carry class + chain + step (TOG-25282).
//!
//! BUILDER CONTRACT (TOG-25285): this file is frozen. Build on the test
//! card's branch, keep every test here verbatim, and make the suite green by
//! changing production code only — promote `crate::backfill_retention_chains`
//! to the production build and replace the `render_backfill_failure` body per
//! the algorithm there, sanitize the store `Display`s so no raw sqlx text
//! reaches a chain, and wire the `ops_backfill` snapshot failure through the
//! renderer. Do not edit the
//! steps constructed below, the hostile samples, or the assertions: they are
//! the spec.
//!
//! Suite map (all offline: no DB, no live Discord):
//!
//! - step vocabulary pins (green now): every step is a distinct short token.
//! - class pin (green now): every gateway class renders with its token, so the
//!   builder's new variants are covered without touching this file.
//! - sanitizer unit pins (green now): `sanitize_chain` redacts the hostile
//!   shapes and keeps classified causes byte-identical.
//! - surface pins (RED now: the scaffold renders class + raw chain with no
//!   step): cursor checkpoint, history put/count, rate-limit client.
//! - step coverage pin (RED now: no step renders): every step carries its
//!   token, covering audit catch-up and snapshot read with no other offline
//!   surface.
//! - store Display pins (RED now: `{0}` passes raw sqlx text through).
//! - red-team pin (RED now: hostile chains leak into the rendered line).
//! - wiring pin (RED now: the snapshot failure never calls the renderer).

use two_bot_store::backfill_cursors::BackfillCursorError;
use two_bot_store::backfill_history::BackfillHistoryError;

use crate::backfill_retention_chains::sanitize_chain;

/// Fake secret URL (same low-entropy fixture shape as the gateway tests: never
/// a credential, never high-entropy, safe for secret scanners).
const SECRET_URL: &str = "postgres://user:hunter2@db.internal/app";
/// Fake bearer token: low-entropy, obviously synthetic.
const BEARER: &str = "Bearer test-bearer-xxxx";
/// Fake PII: reserved example domain, never a real address.
const EMAIL: &str = "operator@example.com";
/// Fake member id: 18-digit snowflake shape, never a real member.
const MEMBER_ID: &str = "987654321098765432";

const HOSTILE: [&str; 4] = [SECRET_URL, BEARER, EMAIL, MEMBER_ID];

#[test]
fn sanitize_chain_redacts_secret_token_pii_and_member_id() {
    for hostile in HOSTILE {
        let clean = sanitize_chain(hostile);
        assert!(
            !clean.contains(hostile),
            "sanitizer leaked {hostile:?}: {clean:?}"
        );
        assert!(
            clean.contains("[redacted]"),
            "sanitizer must mark the redaction: {clean:?}"
        );
    }
    let embedded = format!("fetch {MEMBER_ID} failed for {EMAIL}");
    assert!(
        !sanitize_chain(&embedded).contains(MEMBER_ID),
        "embedded member id must not survive: {embedded:?}"
    );
    assert!(
        !sanitize_chain(&embedded).contains(EMAIL),
        "embedded PII must not survive: {embedded:?}"
    );
}

#[test]
fn store_displays_do_not_passthrough_raw_sqlx_text() {
    // Today's `{0}` passthrough embeds the sqlx Display verbatim: a database
    // error carrying a connection URL leaks it into every failure line.
    let cursor = BackfillCursorError::Db(sqlx::Error::InvalidArgument(SECRET_URL.into()));
    let rendered = cursor.to_string();
    assert!(
        !rendered.contains(SECRET_URL),
        "BackfillCursorError::Db leaked the secret URL: {rendered:?}"
    );
    let history = BackfillHistoryError::Db(sqlx::Error::InvalidArgument(SECRET_URL.into()));
    let rendered = history.to_string();
    assert!(
        !rendered.contains(SECRET_URL),
        "BackfillHistoryError::Db leaked the secret URL: {rendered:?}"
    );
}
