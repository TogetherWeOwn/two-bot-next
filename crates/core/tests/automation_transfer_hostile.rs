//! Hostile-input holds for the automations import parser.
//!
//! Pins the fuzzer's contract for [`two_bot_core::automation_transfer`] in
//! the normal test suite: arbitrary bytes never panic, hang, or over-allocate
//! through [`parse_import_document`], envelope problems fail the whole import
//! before any planning, entry-level problems are counted and never fatal, and
//! oversized entry lists fail bounded with the exact count and bound.
//! Synthetic inputs only: no Discord, network, database, or subprocess.

use serde_json::{json, Value};
use two_bot_core::automation_transfer::{
    max_import_entries, parse_import_document, ImportParseError,
};

/// Drive one decoded body through the parser and assert the fuzzer's
/// accounting invariants: determinism, the envelope gate before planning, and
/// entry problems counted rather than fatal.
fn assert_parser_holds(body: &Value) {
    let max = max_import_entries();
    let first = parse_import_document(body, max);
    assert_eq!(
        parse_import_document(body, max).as_ref().ok(),
        first.as_ref().ok()
    );
    let Ok(import) = first else { return };
    let raw = match body {
        Value::Array(entries) => entries.len(),
        Value::Object(map) => match map.get("commands").and_then(Value::as_array) {
            Some(entries) => entries.len(),
            None => panic!("successful parse without a commands array: {body:?}"),
        },
        _ => panic!("successful parse of a non-document: {body:?}"),
    };
    assert!(raw <= max, "oversized list parsed without TooManyEntries");
    assert!(import.entries.len() + import.invalid_entries <= raw);
    if matches!(body, Value::Object(map) if map.contains_key("version")) {
        assert_eq!(import.entries.len() + import.invalid_entries, raw);
        assert!(import.translation_conflicts.is_empty());
    }
    if raw > 0 {
        assert!(
            matches!(
                parse_import_document(body, raw - 1),
                Err(ImportParseError::TooManyEntries { count, max: bound })
                if count == raw && bound == raw - 1
            ),
            "raw {raw} entries accepted below their own bound"
        );
    }
}

#[test]
fn hostile_byte_inputs_never_panic() {
    let hostile: &[&[u8]] = &[
        b"",
        b"\x00\x01\x02\xff\xfe",
        b"{",
        b"[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
        b"null",
        b"42",
        b"\"just a string\"",
        b"true",
        b"[]",
        b"{}",
        br#"{"version":null,"commands":null}"#,
        br#"{"version":[],"commands":{}}"#,
        br#"{"version":1.5,"commands":[]}"#,
        br#"{"version":18446744073709551616,"commands":[]}"#,
        br#"{"version":"1","commands":[]}"#,
        br#"{"version":true,"commands":[]}"#,
        br#"{"version":1,"commands":null,"overwrite":[1]}"#,
        br#"{"version":1,"commands":[{"name":null}],"schedules":{}}"#,
        br#"[[[[]]],{"command":[]}]"#,
    ];
    for bytes in hostile {
        let Ok(body) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        assert_parser_holds(&body);
    }
    assert!(serde_json::from_slice::<Value>(&[0xff, 0xfe, 0x00]).is_err());
}

#[test]
fn envelope_problems_fail_before_planning() {
    let max = max_import_entries();
    for version in [
        json!(2),
        json!(0),
        json!("1"),
        json!(1.5),
        json!(true),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let rendered = match &version {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        assert_eq!(
            parse_import_document(&json!({"version": version.clone(), "commands": []}), max),
            Err(ImportParseError::UnsupportedVersion(rendered)),
            "version shape {version} must fail the envelope"
        );
    }
    let good_entry = json!({"name":"faq","description":"d","template":"t"});
    for body in [
        json!({"nope": true}),
        json!({"commands": {}}),
        json!({"commands": "faq"}),
        json!({"commands": [good_entry.clone()], "overwrite": "yes"}),
        json!({"commands": [good_entry.clone()], "overwrite": 1}),
        json!({"commands": [good_entry.clone()], "overwrite": null}),
        json!({"version": 1, "commands": {}}),
        json!({"version": 1, "commands": [good_entry.clone()], "schedules": [{"at": "soon"}]}),
        json!("faq"),
        json!(42),
        json!(null),
    ] {
        assert!(
            parse_import_document(&body, max).is_err(),
            "envelope must refuse: {body:?}"
        );
    }
    for schedules in [json!(null), json!([])] {
        let parsed = parse_import_document(
            &json!({"version": 1, "commands": [good_entry.clone()], "schedules": schedules}),
            max,
        )
        .expect("null/empty schedules import commands only");
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.invalid_entries, 0);
    }
}

#[test]
fn entry_problems_are_counted_never_fatal() {
    let max = max_import_entries();
    let parsed = parse_import_document(
        &json!({"version": 1, "commands": [
            {"name": 7, "template": null},
            {"name": "ok", "template": "hi {user}", "text_trigger": 123},
            [1, 2],
            "str",
            null,
            {"name": "", "template": null},
            {"name": "fine", "template": "kept", "text_trigger": null},
        ]}),
        max,
    )
    .expect("entry problems never fail the import");
    assert_eq!(parsed.invalid_entries, 6);
    assert_eq!(
        parsed
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["fine"]
    );
    assert_eq!(
        parsed.entries[0].description,
        "Imported via automations.import"
    );
    assert_eq!(parsed.entries[0].text_trigger, None);

    let parsed = parse_import_document(
        &json!([{"command": "!!!", "response": "a"}, {"command": "faq", "response": "b"}]),
        max,
    )
    .expect("uncleanable MEE6 names never fail the import");
    assert_eq!(parsed.invalid_entries, 0);
    assert_eq!(
        parsed
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["faq"]
    );

    let parsed = parse_import_document(
        &json!([{"command": "faq", "response": "one"}, {"command": "FAQ!", "response": "two"}]),
        max,
    )
    .expect("collisions translate");
    assert_eq!(parsed.translation_conflicts, ["faq"]);
    assert_eq!(parsed.entries[1].text_trigger, None);
}

#[test]
fn hostile_strings_stay_bounded_and_deterministic() {
    let max = max_import_entries();
    let big = "x".repeat(1 << 20);
    let parsed = parse_import_document(
        &json!({"version": 1, "commands": [{"name": "big", "template": big}]}),
        max,
    )
    .expect("large strings parse");
    assert_eq!(parsed.entries.len(), 1);
    assert_eq!(parsed.invalid_entries, 0);
    assert_eq!(
        parse_import_document(
            &json!({"version": 1, "commands": [{"name": "big", "template": big}]}),
            max
        )
        .expect("large strings re-parse")
        .entries,
        parsed.entries
    );
    // Deeply nested JSON fails closed at the decoder's recursion limit.
    let mut deep = String::from("null");
    for _ in 0..1024 {
        deep = format!("[{deep}]");
    }
    assert!(serde_json::from_str::<Value>(&deep).is_err());
    let parsed = parse_import_document(
        &json!({"version": 1, "commands": [{"name": "uni", "template": "Olá 👋 {user} — 東京"}]}),
        max,
    )
    .expect("unicode parses");
    assert_eq!(parsed.entries[0].template, "Olá 👋 {user} — 東京");
}
