//! Structured-log event-name conformance: offline test-only pin of the
//! gateway/session observability vocabularies to
//! `docs/observability-event-catalog.md`.
//!
//! The catalog records every structured-log event name on the gateway cutover
//! path plus the adjacent bounded vocabularies (metric event labels, gateway
//! failure classes, startup error classes, `voice_event` field values). These
//! tests assert the code and the catalog agree exactly, and fail closed on
//! unknowns: adding, removing or renaming an event without updating the
//! catalog (and the const below) turns the suite red. No behavior changes;
//! nothing here touches staging, secrets or the network.

use std::collections::BTreeSet;

// Gateway lifecycle events, partitioned by the file the catalog attributes
// them to. The message string (last argument to the `tracing` macro) is the
// event name; fields such as `sequence` or `guild_id` are context, not names.

// Adjacent emissions: real log lines in the scanned files that belong to a
// neighboring surface (startup/boot wiring, voice command UX), not to the
// gateway session catalog. Listed explicitly so a brand-new message still
// fails closed instead of blending in; each group names its owning area.

/// Macro names that emit a structured-log event. The message is the last
/// string literal inside the invocation; every current callsite keeps the
/// message last, so a callsite that puts a field after the message fails the
/// scan until the callsite (or this extractor) is updated.
const LOG_MACROS: [&str; 5] = ["info", "warn", "error", "debug", "trace"];

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The log-macro name ending at `bang` (the index of `!`), or `None`.
/// Accepts both `warn!(…)` and `tracing::warn!(…)`; rejects longer
/// identifiers that merely end with a macro name (e.g. `my_warn!`).
fn macro_name_before(source: &str, bang: usize) -> Option<&'static str> {
    let prefix = &source[..bang];
    LOG_MACROS.into_iter().find(|name| {
        prefix.ends_with(*name)
            && (prefix.len() == name.len()
                || !is_name_byte(prefix.as_bytes()[prefix.len() - name.len() - 1]))
    })
}

/// Byte index of the `)` closing the paren opened at `open`, skipping
/// over string literals, character literals and `//` line comments so
/// parens inside them do not affect the depth. A `'` that opens a lifetime
/// (`'static`, `'a`) is not a character literal and never swallows the scan.
fn closing_paren(source: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < source.len() {
        match source[i] {
            b'"' => {
                i += 1;
                while i < source.len() {
                    if source[i] == b'\\' {
                        i += 2;
                    } else if source[i] == b'"' {
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            // Only `'\..'` (escape) or `'x'` (one byte, then the closing
            // quote) opens a character literal; any other `'` is a lifetime
            // and falls through as an ordinary byte. A multi-byte character
            // literal holds no paren byte, so it is safe to count through.
            b'\''
                if i + 1 < source.len()
                    && (source[i + 1] == b'\\'
                        || (i + 2 < source.len() && source[i + 2] == b'\'')) =>
            {
                i += 1;
                while i < source.len() {
                    if source[i] == b'\\' {
                        i += 2;
                    } else if source[i] == b'\'' {
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'/' if i + 1 < source.len() && source[i + 1] == b'/' => {
                while i < source.len() && source[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// String literals inside `body`, without their quotes, in order. Handles the
/// standard `\"` escapes; a literal spanning lines would fail closed below.
fn string_literals(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                } else if bytes[j] == b'"' {
                    break;
                } else {
                    j += 1;
                }
            }
            if j < bytes.len() {
                out.push(&body[i + 1..j]);
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// Every `tracing` message literal in `source`, in file order: for each log
/// macro invocation, the last string literal is the event name. Panics on a
/// macro with no literal so a new emission style fails closed instead of
/// passing silently.
fn traced_messages(source: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = source[search_from..].find("!(") {
        let bang = search_from + rel;
        let found = macro_name_before(source, bang);
        // The byte after `!` is `(`, so the invocation opens at `bang + 1`.
        if found.is_some() {
            let open = bang + 1;
            if let Some(close) = closing_paren(source.as_bytes(), open) {
                let body = &source[open + 1..close];
                let literals = string_literals(body);
                match literals.last() {
                    Some(message) => out.push(*message),
                    None => panic!(
                        "log macro without a message literal fails closed; body starts: {}",
                        body.chars().take(80).collect::<String>()
                    ),
                }
                search_from = close + 1;
                continue;
            }
        }
        search_from = bang + 2;
    }
    out
}

fn sorted_unique(items: Vec<&str>) -> Vec<&str> {
    let set: BTreeSet<&str> = items.into_iter().collect();
    set.into_iter().collect()
}

/// `crates/bot/src/eventsub_http.rs`: the unique Twitch EventSub receiver
/// messages. Read from disk so a missing receiver fails this test without
/// breaking compilation of the whole suite.
const EVENTSUB_RS_EVENTS: [&str; 9] = [
    "eventsub delivery refused",
    "eventsub delivery classification failed",
    "challenge answered",
    "notification acknowledged",
    "revocation acknowledged",
    "delivery ignored",
    "delivery child failed; durable claim fences retain uncertainty",
    "receiver shutdown deadline exhausted with delivery children unfinished",
    "receiver shutdown deadline exhausted; unfinished delivery claims remain fenced",
];

/// Test-only emissions inside the receiver file's `#[cfg(test)]` module,
/// mirroring `TEST_ONLY_EMISSIONS` for the scoped sources: they never run
/// in production and carry no `event` field, but the disk read sees the
/// whole file, so they join the known set explicitly instead of failing
/// the scan.
const EVENTSUB_TEST_ONLY_EMISSIONS: [&str; 1] = [
    // Secret-reload log-capture self-check: proves the test recorder
    // observes events; asserts on the text, ships no behavior.
    "reload log capture live",
];

fn eventsub_receiver_source() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/eventsub_http.rs");
    std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "eventsub receiver source unreadable at {} ({err}); \
             the receiver slice must land crates/bot/src/eventsub_http.rs",
            path.display()
        )
    })
}

/// The receiver emits exactly the cataloged message set, each callsite
/// carrying the bounded `event = "eventsub_receiver"` field and no other
/// `event` value: a renamed, added or unfielded emission fails closed here
/// even though `eventsub_http.rs` is outside the six scanned sources.
#[test]
fn eventsub_receiver_emissions_match_the_catalog() {
    let source = eventsub_receiver_source();
    let traced = traced_messages(&source);
    let mut known = EVENTSUB_RS_EVENTS.to_vec();
    known.extend(EVENTSUB_TEST_ONLY_EMISSIONS);
    assert_eq!(
        sorted_unique(traced.clone()),
        sorted_unique(known),
        "eventsub receiver emitted an uncataloged message or dropped a cataloged one: \
         record it in docs/observability-event-catalog.md and EVENTSUB_RS_EVENTS together"
    );
    // Every receiver log callsite must carry the bounded field, and it must
    // be the only `event` value in the file. Count the field literals
    // against the receiver callsites (test-only emissions carry no field)
    // so a callsite that drops the field fails.
    let receiver_callsites = traced
        .iter()
        .copied()
        .filter(|message| !EVENTSUB_TEST_ONLY_EMISSIONS.contains(message))
        .count();
    let fielded = source.matches("event = \"eventsub_receiver\"").count();
    assert_eq!(
        fielded, receiver_callsites,
        "every eventsub receiver log callsite carries event = \"eventsub_receiver\" \
         ({fielded} fielded of {receiver_callsites} receiver callsites)"
    );
}
