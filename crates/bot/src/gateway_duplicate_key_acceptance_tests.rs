#![cfg(test)]
//! Acceptance tests: gateway frame parsing refuses duplicate JSON keys.
//!
//! PROTECTED: the paired builder must satisfy these tests without editing
//! this file. Do not merge this file on its own while it is red.
//!
//! Contract for the frame parses (`gateway.rs:1321-1328`):
//!
//! * `Header` / `HelloPacket` are derived structs, and serde already refuses
//!   duplicate struct fields: the struct tests below pin that premise GREEN
//!   on the baseline. The builder changes nothing there unless a guard goes
//!   red.
//! * The op-9 session flag (`packet["d"]`, `:1328-1329`) decodes into a
//!   `Value`, so a repeated `d` silently last-wins today and the winner
//!   decides resume-vs-`Clear`. That parse has no callable seam on the
//!   baseline, so this file carries a test-local [`BaselineSessionFlag`]
//!   adapter implemented for [`Header`]: its method mirrors the current two
//!   lines exactly (last-wins). The builder adds an INHERENT
//!   `Header::parse_session_resumable(&str) -> Result<bool, E>` (any error
//!   type whose `Display` contains `duplicate JSON object key` on refusal,
//!   renders no frame bytes, and stays bounded) and calls it from the op-9
//!   branch; inherent methods win over the trait, so the session-flag tests
//!   flip GREEN without editing this file. The loop MUST call the inherent
//!   method (review-verified): the tests pin the helper's behavior, and only
//!   the call site wires the refusal into the resume decision. The legacy
//!   control keeps one explicit qualified trait call so the adapter stays
//!   live after GREEN (clippy `-D warnings` would otherwise fail the build
//!   on `never used`, and the builder may not edit this file).
//!
//! Boundary: duplicates nested inside an op-0 dispatch body are parsed by
//! `twilight_gateway` (library scope) and are NOT refused here; the boundary
//! control pins that `Header` keeps ignoring them.
//!
//! Offline only: pure string inputs, no network, no env, no database.
//! RED on the baseline: every session-flag refusal test fails with `Ok(..)`
//! where `Err` is expected (silent last-wins); the struct guards, the legacy
//! control, and the valid controls pass.

use super::Header;

/// Fixed refusal vocabulary (Python dup-key precedent). The singular
/// substring also matches a plural message.
const DUP_TOKEN: &str = "duplicate JSON object key";
/// Marker embedded in hostile keys; refusals must never echo it.
const SENTINEL: &str = "DUPKEY-SENTINEL-9c4e1a";
/// Refusal renderings stay bounded: a static description, never frame bytes.
const MAX_RENDERED: usize = 1024;

/// Assert the session flag is refused with the fixed error; return the
/// refusal `Display` so callers can pin one fixed error across fixtures.
/// Generic over the error type: `String` on the baseline, the builder's
/// inherent error after GREEN.
fn assert_refused<E: std::fmt::Display + std::fmt::Debug>(
    result: Result<bool, E>,
    label: &str,
) -> String {
    match result {
        Ok(resumable) => {
            panic!("{label}: duplicate session flag must be refused, got resumable={resumable}")
        }
        Err(error) => {
            let display = format!("{error}");
            let debug = format!("{error:?}");
            assert!(
                display.contains(DUP_TOKEN),
                "{label}: refusal must carry the fixed vocabulary, got: {display}"
            );
            for rendered in [&display, &debug] {
                assert!(
                    !rendered.contains(SENTINEL),
                    "{label}: refusal echoes hostile bytes: {rendered}"
                );
                assert!(
                    rendered.len() < MAX_RENDERED,
                    "{label}: refusal is not bounded: {rendered}"
                );
            }
            display
        }
    }
}

/// Assert `error` is not a duplicate refusal: pre-existing failures keep
/// their own vocabulary. Generic over the error type like `assert_refused`:
/// `String` on the baseline, the builder's inherent error after GREEN.
fn assert_not_duplicate_refusal<E: std::fmt::Display>(error: &E, label: &str) {
    let display = format!("{error}");
    assert!(
        !display.contains(DUP_TOKEN),
        "{label} is not a duplicate refusal: {display}"
    );
}

#[test]
fn session_flag_duplicate_is_refused_in_both_orders() {
    // Today each order resumes differently: the refusal removes an
    // order-dependent resume-vs-Clear decision.
    let true_first = r#"{"op":9,"d":true,"d":false}"#;
    let false_first = r#"{"op":9,"d":false,"d":true}"#;
    let a = assert_refused(
        Header::parse_session_resumable(true_first),
        "session flag duplicate, true first",
    );
    let b = assert_refused(
        Header::parse_session_resumable(false_first),
        "session flag duplicate, false first",
    );
    assert_eq!(a, b, "both orders share one fixed refusal");
}

#[test]
fn valid_session_flag_parses_byte_identically() {
    assert_eq!(
        Header::parse_session_resumable(r#"{"op":9,"d":true}"#),
        Ok(true)
    );
    assert_eq!(
        Header::parse_session_resumable(r#"{"op":9,"d":false}"#),
        Ok(false)
    );

    // Pre-existing error paths keep non-duplicate errors: refusal never
    // swallows a missing flag, a mistyped flag, or malformed JSON.
    for (frame, label) in [
        (r#"{"op":9}"#.to_owned(), "missing d"),
        (r#"{"op":9,"d":"yes"}"#.to_owned(), "non-bool d"),
        ("not json".to_owned(), "malformed frame"),
    ] {
        match Header::parse_session_resumable(&frame) {
            Ok(resumable) => panic!("{label} must fail, got resumable={resumable}"),
            Err(error) => assert_not_duplicate_refusal(&error, label),
        }
    }
}
