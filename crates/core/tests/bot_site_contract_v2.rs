//! Bot-site contract v2 conformance (`docs/bot-site-contract.md` §2).
//!
//! Hermetic: `tests/fixtures/bot-site-contract-v2.json` holds golden
//! request/result pairs per verb; this file only drives the production
//! validators in `two_bot_core::internal_actions` and checks shapes.
//! The voice verbs exercise the allowlist and flag gates. The remaining verbs
//! have shape checks until their implementations land.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use two_bot_core::internal_actions::{
    assert_allowed, is_implemented, is_snowflake, needs_idempotency_key, ErrorCode, InternalFlags,
    VoiceMoveOutcome, VoiceMoveRequest,
};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/bot-site-contract-v2.json"))
        .expect("contract v2 fixture parses")
}

fn verb<'a>(fixture: &'a Value, name: &str) -> &'a Value {
    &fixture["verbs"][name]
}

fn body(value: &Value) -> Map<String, Value> {
    value.as_object().expect("request object").clone()
}

fn flags_with(flag: &str) -> InternalFlags {
    InternalFlags::from_map(&HashMap::from([(flag.to_owned(), "1".to_owned())]))
}

fn flags_empty() -> InternalFlags {
    InternalFlags::from_map(&HashMap::new())
}

#[test]
fn snapshot_request_is_allowlisted_and_flag_gated() {
    let fx = fixture();
    let v = verb(&fx, "voice.snapshot");
    let request = body(&v["request"]);
    assert_eq!(request["action"], "voice.snapshot");
    assert!(is_implemented("voice.snapshot"));
    assert!(!needs_idempotency_key("voice.snapshot"));
    assert_allowed(
        "voice.snapshot",
        &flags_with("TWO_INTERNAL_ALLOW_VOICE_SNAPSHOT"),
        true,
        true,
    )
    .expect("flagged-on snapshot is allowed");
    let err = assert_allowed("voice.snapshot", &flags_empty(), true, true)
        .expect_err("flag-off snapshot is refused");
    assert_eq!(err.code, ErrorCode::ActionNotAllowed);
}

#[test]
fn move_member_request_and_outcomes_match_the_closed_vocab() {
    let fx = fixture();
    let v = verb(&fx, "voice.move_member");
    use VoiceMoveOutcome::*;
    let request = body(&v["request"]);
    let action = "voice.move_member";
    assert_eq!(request["action"], action);
    assert_eq!(v["implemented"], true);
    assert!(is_implemented(action));
    let gate_flag = v["gate_flag"].as_str().expect("voice move gate flag");
    assert_eq!(gate_flag, "TWO_INTERNAL_ALLOW_VOICE_MOVE");
    let stage_flags = |env: &str, value: &str| {
        InternalFlags::from_map(&HashMap::from([
            ("TWO_DEPLOY_ENV".to_owned(), env.to_owned()),
            (gate_flag.to_owned(), value.to_owned()),
        ]))
    };
    for flags in [
        flags_empty(),
        flags_with(gate_flag),
        stage_flags("staging", "01"),
        stage_flags("production", "1"),
    ] {
        assert_eq!(
            assert_allowed(action, &flags, true, true).unwrap_err().code,
            ErrorCode::ActionNotAllowed
        );
    }
    assert_allowed(action, &stage_flags("staging", "1"), true, true)
        .expect("explicit staging gate allows the verb");
    assert!(!needs_idempotency_key(action));
    let validated = VoiceMoveRequest::validate(&request).expect("valid self-move payload");
    assert_eq!(request["discord_id"], validated.discord_id());
    assert_eq!(request["channel_id"], validated.channel_id());
    let outcomes: Vec<&str> = v["outcomes"]
        .as_array()
        .expect("outcomes array")
        .iter()
        .map(|o| o.as_str().expect("outcome str"))
        .collect();
    assert_eq!(
        outcomes,
        [
            Moved,
            AlreadyInRoom,
            NotConnected,
            NotPermitted,
            RoomFull,
            RoomGone,
            BotNotPermitted,
            DiscordUnavailable,
            RateLimited
        ]
        .map(VoiceMoveOutcome::as_str)
    );
    let moved_result = &v["results"][Moved.as_str()];
    assert_eq!(moved_result["outcome"], Moved.as_str());
    assert!(is_snowflake(
        moved_result["from_channel_id"].as_str().unwrap()
    ));
    let results = v["results"].as_object().expect("results object");
    assert_eq!(results.len(), 7);
    for outcome in [
        AlreadyInRoom,
        NotConnected,
        NotPermitted,
        RoomFull,
        RoomGone,
        BotNotPermitted,
    ] {
        let name = outcome.as_str();
        assert_eq!(results[name], json!({"outcome": name}));
    }
    let refusals = v["refusals"].as_object().expect("refusals object");
    assert_eq!(refusals.len(), 2);
    for outcome in [DiscordUnavailable, RateLimited] {
        let name = outcome.as_str();
        assert_eq!(
            refusals[name],
            json!({"status": outcome.status(), "body": {
                "ok": false, "request_id": "00000000000000000000000001",
                "error": {"code": name, "message": "request refused", "retryable": true}
            }})
        );
    }
}
