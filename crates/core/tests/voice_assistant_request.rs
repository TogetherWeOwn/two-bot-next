//! Hermetic V12b acceptance cases against the public template-assistant
//! request builder and reply parser.

use std::collections::BTreeSet;

use proptest::prelude::*;
use serde_json::{json, Value};
use two_bot_core::voice_assistant_request::{
    parse_reply, AssistantRequest, ModelName, ReplyError, TemplateIssue, DEFAULT_NO_GAME_LABEL,
    MAX_REPLY_BYTES, SYSTEM_PROMPT,
};

// Token-safe and lowercase, so `@@{MARKER}@@` parses as an unknown token whose
// name the parser keeps verbatim.
const MARKER: &str = "leak_marker_7f3a";

fn model() -> ModelName {
    ModelName::new("example-model").expect("valid model name")
}

fn build(request: &str, templates: &[&str], label: &str, locale: &str) -> AssistantRequest {
    AssistantRequest::new(request, templates.iter().copied(), label, locale)
        .expect("non-blank request")
}

fn keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .expect("JSON object")
        .keys()
        .cloned()
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// Check the serialized body against the allowlist and return the decoded
/// user payload.
fn allowlisted_payload(body: &str) -> Value {
    let body: Value = serde_json::from_str(body).expect("body is JSON");
    assert_eq!(keys(&body), set(&["model", "messages"]));
    let messages = body["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 2);
    for message in messages {
        assert_eq!(keys(message), set(&["role", "content"]));
    }
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], SYSTEM_PROMPT);
    assert_eq!(messages[1]["role"], "user");
    let payload: Value = serde_json::from_str(
        messages[1]["content"]
            .as_str()
            .expect("user content string"),
    )
    .expect("user content is JSON");
    assert_eq!(
        keys(&payload),
        set(&["request", "guild_templates", "no_game_label", "locale"])
    );
    assert!(payload["request"].is_string());
    assert!(payload["no_game_label"].is_string());
    assert!(payload["locale"].is_string());
    assert!(payload["guild_templates"]
        .as_array()
        .expect("templates array")
        .iter()
        .all(Value::is_string));
    payload
}

fn envelope(content: &str) -> Vec<u8> {
    json!({
        "id": "reply-1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    })
    .to_string()
    .into_bytes()
}

fn suggestions(items: Value) -> Vec<u8> {
    envelope(&json!({ "suggestions": items }).to_string())
}

fn one(template: &str) -> Vec<u8> {
    suggestions(json!([{ "template": template, "explanation": "why" }]))
}

fn assert_no_echo(error: ReplyError) {
    assert!(!error.to_string().contains(MARKER), "{error}");
    assert!(!format!("{error:?}").contains(MARKER), "{error:?}");
}

#[test]
fn request_body_has_only_allowlisted_fields() {
    let request = build(
        "Rooms named after the game",
        &["@@owner@@'s room"],
        "",
        "de",
    );
    let payload = allowlisted_payload(&request.chat_completions_json(&model()));
    assert_eq!(payload["request"], "Rooms named after the game");
    assert_eq!(payload["guild_templates"], json!(["@@owner@@'s room"]));
    assert_eq!(payload["no_game_label"], DEFAULT_NO_GAME_LABEL);
    assert_eq!(payload["locale"], "de");
}

#[test]
fn ids_are_redacted_from_every_free_text_field() {
    let request = build(
        "Make <@123456789012345678> stand out, not 12345678901234",
        &["{{ROLE:987654321098765432 ?? VIP // ##}}"],
        "Idle 111111111111111",
        "en-US",
    );
    assert_eq!(
        request.request(),
        "Make <@ID> stand out, not 12345678901234"
    );
    assert_eq!(request.guild_templates(), ["{{ROLE:ID ?? VIP // ##}}"]);
    assert_eq!(request.no_game_label(), "Idle ID");
}

#[test]
fn malformed_replies_get_typed_errors_without_echo() {
    let leak = format!("{MARKER} <@123456789012345678>");
    let wrong_shape =
        |at: &'static str| -> Result<(), ReplyError> { Err(ReplyError::WrongShape { at }) };
    let cases: Vec<(Vec<u8>, Result<(), ReplyError>)> = vec![
        (
            format!("not json {leak}").into_bytes(),
            Err(ReplyError::NotJson),
        ),
        (vec![0xff, 0xfe, b'{'], Err(ReplyError::NotJson)),
        (
            format!("{{\"id\":\"{leak}\",\"id\":\"b\",\"choices\":[]}}").into_bytes(),
            Err(ReplyError::DuplicateKeys),
        ),
        (json!([leak]).to_string().into_bytes(), wrong_shape("body")),
        (
            json!({"error": {"message": leak}}).to_string().into_bytes(),
            Err(ReplyError::EndpointError),
        ),
        (
            json!({"result": leak}).to_string().into_bytes(),
            wrong_shape("choices"),
        ),
        (
            json!({"choices": []}).to_string().into_bytes(),
            wrong_shape("choices"),
        ),
        (
            json!({"choices": [{"text": leak}]})
                .to_string()
                .into_bytes(),
            wrong_shape("choices[0].message"),
        ),
        (
            json!({"choices": [{"message": {"content": null, "refusal": leak}}]})
                .to_string()
                .into_bytes(),
            wrong_shape("choices[0].message.content"),
        ),
        (envelope(&leak), Err(ReplyError::ContentNotJson)),
        (
            envelope(&json!({ "names": [leak] }).to_string()),
            wrong_shape("suggestions"),
        ),
        (
            envelope(&json!({ "suggestions": leak }).to_string()),
            wrong_shape("suggestions"),
        ),
        (suggestions(json!([])), Err(ReplyError::NoSuggestions)),
        (
            suggestions(json!([leak])),
            wrong_shape("suggestions[].template"),
        ),
        (
            suggestions(json!([{ "explanation": leak }])),
            wrong_shape("suggestions[].template"),
        ),
        (
            suggestions(json!([{ "template": "##", "explanation": 7 }])),
            wrong_shape("suggestions[].explanation"),
        ),
        (
            one(&format!("@@{MARKER}@@")),
            Err(ReplyError::InvalidTemplate {
                index: 0,
                issue: TemplateIssue::UnknownToken,
            }),
        ),
        (
            one(&format!("<<{MARKER}")),
            Err(ReplyError::InvalidTemplate {
                index: 0,
                issue: TemplateIssue::UnbalancedDelimiter,
            }),
        ),
        (
            one(&format!("{MARKER}\nnext line")),
            Err(ReplyError::InvalidTemplate {
                index: 0,
                issue: TemplateIssue::ControlCharacter,
            }),
        ),
        (
            one("   "),
            Err(ReplyError::InvalidTemplate {
                index: 0,
                issue: TemplateIssue::Blank,
            }),
        ),
    ];
    for (body, expected) in cases {
        let result = parse_reply(&body).map(|_| ());
        assert_eq!(result, expected, "{}", String::from_utf8_lossy(&body));
        assert_no_echo(result.unwrap_err());
    }

    let oversize = MARKER.repeat(MAX_REPLY_BYTES / MARKER.len() + 1);
    assert_no_echo(parse_reply(oversize.as_bytes()).unwrap_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn property_arbitrary_bytes_never_panic(body in prop::collection::vec(any::<u8>(), 0..4096)) {
        let _ = parse_reply(&body);
    }

}
