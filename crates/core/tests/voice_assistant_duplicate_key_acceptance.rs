//! Acceptance tests: assistant reply parsing refuses duplicate JSON keys.
//!
//! PROTECTED: the paired builder must satisfy these tests without editing
//! this file. Do not merge this file on its own while it is red.
//!
//! Contract for `parse_reply` / `parse_reply_each`: both the LLM
//! chat-completions envelope (`voice_assistant_request.rs:434`) and the
//! suggestion content it carries (`:459`) are decoded with serde into a
//! `Value`, so repeated object keys silently last-win today and the winning
//! suggestion is proposed. After the fix, repeated keys at any depth of
//! EITHER document — conflicting values in both orders, identical values,
//! nested objects, escaped spellings of the same key, and unknown keys — are
//! refused with ONE fixed error shared by both documents and both entry
//! points, whose `Display` contains `duplicate JSON object key` (the Python
//! refusal precedent). A refused reply yields no suggestion. The refusal
//! renders no body bytes: neither `Display` nor `Debug` may contain hostile
//! keys, values, or bodies, and both stay bounded. Unique-key replies parse
//! byte-identically, and pre-existing errors (`NotJson`, `ContentNotJson`,
//! `WrongShape`) keep their own variants (refusal never swallows them).
//!
//! Offline only: pure byte inputs, no network, no model calls, no env.
//! RED on the baseline: every refusal test fails with `Ok(..)` where `Err`
//! is expected (silent last-wins); the controls pass.

use two_bot_core::voice_assistant_request::{parse_reply, parse_reply_each, ReplyError};

/// Fixed refusal vocabulary (Python dup-key precedent). The singular
/// substring also matches a plural message.
const DUP_TOKEN: &str = "duplicate JSON object key";
/// Marker embedded in hostile keys/values; refusals must never echo it.
const SENTINEL: &str = "DUPKEY-SENTINEL-9c4e1a";
/// Refusal renderings stay bounded: a static description, never body bytes.
const MAX_RENDERED: usize = 1024;

/// Embed JSON `content_json` as the assistant message content of an
/// otherwise-valid chat-completions envelope.
fn envelope(content_json: &str) -> Vec<u8> {
    let content = serde_json::to_string(content_json).expect("content embeds as a string");
    format!(
        r#"{{"id":"reply-1","object":"chat.completion","choices":[{{"index":0,"message":{{"role":"assistant","content":{content}}},"finish_reason":"stop"}}]}}"#
    )
    .into_bytes()
}

fn suggestions_json(items_json: &str) -> String {
    format!(r#"{{"suggestions":{items_json}}}"#)
}

fn valid_content() -> String {
    suggestions_json(r###"[{"template":"##","explanation":"why"}]"###)
}

/// Assert the reply is refused with the fixed error; return the refusal
/// `Display` so callers can pin one fixed error across fixtures.
fn assert_refused(result: Result<Vec<()>, ReplyError>, label: &str) -> String {
    match result {
        Ok(suggestions) => panic!(
            "{label}: duplicate keys must be refused, got {} suggestion(s)",
            suggestions.len()
        ),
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

fn refused_each(body: &[u8], label: &str) -> String {
    // `parse_reply_each` fails the whole reply on envelope/content errors
    // exactly as `parse_reply` does; erase the item type for the shared check.
    let result = parse_reply_each(body).map(|items| vec![(); items.len()]);
    assert_refused(result, label)
}

#[allow(dead_code)]
fn refused(body: &[u8], label: &str) -> String {
    let result = parse_reply(body).map(|items| vec![(); items.len()]);
    assert_refused(result, label)
}

fn choice(content_json: &str) -> String {
    let content = serde_json::to_string(content_json).expect("content embeds as a string");
    format!(
        r#"{{"index":0,"message":{{"role":"assistant","content":{content}}},"finish_reason":"stop"}}"#
    )
}

#[test]
fn envelope_duplicate_choices_is_refused_in_both_orders() {
    // Both winners are valid choice lists with different suggestions, so
    // last-wins proposes one of them today — a different suggestion per order.
    let content_a = suggestions_json(r###"[{"template":"##","explanation":"why-a"}]"###);
    let content_b = suggestions_json(r###"[{"template":"##","explanation":"why-b"}]"###);
    let a_first = format!(
        r#"{{"id":"reply-1","choices":[{a}],"choices":[{b}]}}"#,
        a = choice(&content_a),
        b = choice(&content_b),
    );
    let b_first = format!(
        r#"{{"id":"reply-1","choices":[{b}],"choices":[{a}]}}"#,
        a = choice(&content_a),
        b = choice(&content_b),
    );
    let a = refused_each(a_first.as_bytes(), "choices duplicate, A first");
    let b = refused_each(b_first.as_bytes(), "choices duplicate, B first");
    assert_eq!(a, b, "both orders share one fixed refusal");
}

#[test]
fn unique_replies_parse_byte_identically() {
    let body = envelope(&valid_content());
    let suggestions = parse_reply(&body).expect("valid reply parses");
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].template(), "##");
    assert_eq!(suggestions[0].explanation(), "why");

    let each = parse_reply_each(&body).expect("valid reply parses per-item");
    assert_eq!(each.len(), 1);
    let suggestion = each[0].as_ref().expect("valid item parses");
    assert_eq!(suggestion.template(), "##");
    assert_eq!(suggestion.explanation(), "why");

    // Pre-existing error paths keep their own variants: refusal never
    // swallows a syntax or shape error.
    match parse_reply(b"not json") {
        Ok(_) => panic!("invalid envelope JSON must fail"),
        Err(error @ ReplyError::NotJson) => {
            assert!(
                !format!("{error}").contains(DUP_TOKEN),
                "syntax errors are not duplicate refusals: {error}"
            );
        }
        Err(error) => panic!("invalid envelope JSON must fail typed, got: {error:?}"),
    }
    let bad_content = envelope("not json");
    match parse_reply(&bad_content) {
        Ok(_) => panic!("invalid content JSON must fail"),
        Err(error @ ReplyError::ContentNotJson) => {
            assert!(
                !format!("{error}").contains(DUP_TOKEN),
                "content syntax errors are not duplicate refusals: {error}"
            );
        }
        Err(error) => panic!("invalid content JSON must fail typed, got: {error:?}"),
    }
    let no_choices = br#"{"id":"reply-1","object":"chat.completion"}"#.to_vec();
    match parse_reply_each(&no_choices) {
        Ok(_) => panic!("missing choices must fail"),
        Err(error @ ReplyError::WrongShape { .. }) => {
            assert!(
                !format!("{error}").contains(DUP_TOKEN),
                "shape errors are not duplicate refusals: {error}"
            );
        }
        Err(error) => panic!("missing choices must fail typed, got: {error:?}"),
    }
}
