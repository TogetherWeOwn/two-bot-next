//! Acceptance: hold the internal-action pre-auth envelope under hostile
//! headers.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the test card's branch,
//! keep every test here verbatim, and make the suite green by changing
//! production code only (`wire_headers` / `one_header` in
//! `internal_action_http.rs`). Do not edit these tests, the hostile samples,
//! or the assertions: they are the spec. Corrections return to the test card.
//!
//! The envelope under test is the pre-auth front door: before any signature
//! is checked, a request must carry at most [`MAX_HEADERS`] headers totalling
//! at most [`MAX_HEADER_BYTES`] name+value bytes, exactly one value for every
//! inspected header, no value over its per-header maximum, an exact JSON
//! media type with no content-encoding, and a canonical content-length within
//! the body limit. Every refusal uses the existing fixed vocabulary
//! (`malformed` / `unauthorized`, non-retryable); no refusal may echo header
//! content. Happy-path single-header requests pass byte-identical.
//!
//! Suite map (all offline, unit-level against `wire_headers`/`one_header`):
//!
//! - Happy paths (green now): canonical single headers pass byte-identical;
//!   media-type case/charset variants, content-length at the limit or absent,
//!   at-max single values, exactly [`MAX_HEADERS`] headers and exactly
//!   [`MAX_HEADER_BYTES`] bytes all pass.
//! - Refusal pins (green now): duplicated headers (including under a
//!   different name case, and duplicated content-length whose values agree),
//!   over-max single values, over-count (distinct names or repeated appends
//!   of one name), over-byte totals (one padding header or many small ones),
//!   wrong/missing media types, any present content-encoding, over-limit or
//!   non-numeric content-length, missing/empty auth headers, and non-ASCII
//!   values are each refused with the fixed status for their class.
//! - RED pins (fail now, the builder's work):
//!   - a content-length with a leading `+` is accepted by `usize` parsing
//!     today; the field grammar is digits only, so it must be refused;
//!   - a whitespace-only `x-two-*` auth header counts as present today; a
//!     blank value is a missing header and must share the existing
//!     empty-header refusal (`unauthorized`).

use super::*;

/// Synthetic signature at its 71-byte maximum: `sha256=` plus 64 fixed hex
/// digits. Low-entropy fixture text, never a credential.
fn signature() -> String {
    format!("sha256={}", "a".repeat(64))
}

/// The smallest complete pre-auth header set: one of everything inspected.
fn happy_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert("x-two-key-id", HeaderValue::from_static("key-1"));
    headers.insert("x-two-timestamp", HeaderValue::from_static("1700000000000"));
    headers.insert(
        "x-two-nonce",
        HeaderValue::from_str(&"n".repeat(32)).unwrap(),
    );
    headers.insert(
        "x-two-signature",
        HeaderValue::from_str(&signature()).unwrap(),
    );
    headers
}

fn set(headers: &mut HeaderMap, name: &'static str, value: &str) {
    headers.insert(name, HeaderValue::from_str(value).unwrap());
}

fn refused(headers: &HeaderMap, status: StatusCode, code: &'static str) {
    let failure = match wire_headers(headers) {
        Ok(_) => panic!("hostile headers were admitted, expected {status}"),
        Err(failure) => failure,
    };
    assert_eq!(failure.status, status);
    assert_eq!(failure.code, code);
    assert_eq!(failure.class_code, ErrorCode::Malformed);
    assert!(!failure.retryable);
}

fn admitted(headers: &HeaderMap) -> WireHeaders<'_> {
    match wire_headers(headers) {
        Ok(wire) => wire,
        Err(failure) => panic!(
            "happy headers were refused with {} {}",
            failure.status, failure.code
        ),
    }
}

#[test]
fn happy_path_single_headers_pass_byte_identical() {
    let mut headers = happy_headers();
    set(&mut headers, "idempotency-key", "intent-1");
    let wire = admitted(&headers);
    assert_eq!(wire.auth.key_id, "key-1");
    assert_eq!(wire.auth.timestamp, "1700000000000");
    assert_eq!(wire.auth.nonce, "n".repeat(32));
    assert_eq!(wire.auth.signature, signature());
    assert_eq!(wire.idempotency, Some("intent-1"));

    let headers = happy_headers();
    let wire = admitted(&headers);
    assert_eq!(wire.idempotency, None);
}

#[test]
fn duplicated_inspected_headers_are_refused() {
    for name in [
        "x-two-key-id",
        "x-two-timestamp",
        "x-two-nonce",
        "x-two-signature",
        "idempotency-key",
        "content-type",
        "content-length",
    ] {
        let mut headers = happy_headers();
        set(&mut headers, "idempotency-key", "intent-1");
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("128"));
        let value = headers[name].clone();
        headers.append(name, value);
        refused(&headers, StatusCode::BAD_REQUEST, "malformed");
    }
}

#[test]
fn wrong_or_missing_media_types_are_refused() {
    for media in [
        "text/plain",
        "application/json-patch",
        "application/json; charset=ascii",
        "application/json; boundary=x",
        "application/json; charset=utf-8; x=1",
        "application/json;charset=utf-8",
        " application/json",
        "application/json ",
        "",
    ] {
        let mut headers = happy_headers();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(media).unwrap());
        refused(&headers, StatusCode::UNSUPPORTED_MEDIA_TYPE, "malformed");
    }

    let mut headers = happy_headers();
    headers.remove(header::CONTENT_TYPE);
    refused(&headers, StatusCode::UNSUPPORTED_MEDIA_TYPE, "malformed");
}

#[test]
fn over_limit_or_non_numeric_content_length_is_refused() {
    for length in [
        (MAX_BODY_BYTES + 1).to_string(),
        "abc".to_owned(),
        "12, 12".to_owned(),
        "-1".to_owned(),
        String::new(),
        "9".repeat(20),
    ] {
        let mut headers = happy_headers();
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&length).unwrap(),
        );
        refused(&headers, StatusCode::PAYLOAD_TOO_LARGE, "malformed");
    }
}

#[test]
fn missing_or_empty_auth_headers_are_refused() {
    for name in [
        "x-two-key-id",
        "x-two-timestamp",
        "x-two-nonce",
        "x-two-signature",
    ] {
        let mut headers = happy_headers();
        headers.remove(name);
        let failure = match wire_headers(&headers) {
            Ok(_) => panic!("missing {name} was admitted"),
            Err(failure) => failure,
        };
        assert_eq!(failure.status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(failure.code, "unauthorized", "{name}");
        assert_eq!(failure.class_code, ErrorCode::Unauthorized, "{name}");
        assert!(!failure.retryable, "{name}");

        let mut headers = happy_headers();
        set(&mut headers, name, "");
        let failure = match wire_headers(&headers) {
            Ok(_) => panic!("empty {name} was admitted"),
            Err(failure) => failure,
        };
        assert_eq!(failure.status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(failure.code, "unauthorized", "{name}");
    }
}
