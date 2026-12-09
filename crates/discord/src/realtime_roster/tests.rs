use serde_json::{json, Value};

use super::*;

const GUILD_ID: Id<GuildMarker> = Id::new(10);

fn dispatch(kind: &str, body: Value) -> String {
    json!({"op": 0, "s": 12, "t": kind, "d": body}).to_string()
}

fn operation(kind: &str, body: Value) -> Value {
    let op = project(GUILD_ID, &dispatch(kind, body))
        .expect("supported dispatch")
        .expect("allowlisted operation");
    let bytes = wire::encode_delta(
        wire_id(GUILD_ID),
        9,
        wire::WireTime(OffsetDateTime::UNIX_EPOCH),
        &[op],
    )
    .expect("valid realtime delta");
    let decoded: Value = serde_json::from_slice(&bytes).expect("delta JSON");
    decoded["ops"][0].clone()
}

#[test]
fn missing_null_or_duplicate_screening_cannot_become_cleared() {
    let body = json!({"guild_id": "10", "user": {"id": "42"}, "roles": []});
    for kind in ["GUILD_MEMBER_ADD", "GUILD_MEMBER_UPDATE"] {
        for input in [
            body.clone(),
            json!({"guild_id": "10", "user": {"id": "42"}, "roles": [], "pending": null}),
        ] {
            assert!(matches!(
                project(GUILD_ID, &dispatch(kind, input)),
                Err(ProjectionError::MissingScreeningState)
            ));
        }
    }
    assert!(matches!(
        project(
            GUILD_ID,
            r#"{"op":0,"t":"GUILD_MEMBER_UPDATE","d":{"guild_id":"10","user":{"id":"42"},"roles":[],"pending":true,"pending":false}}"#
        ),
        Err(ProjectionError::MalformedDispatch)
    ));
}

fn event() -> Value {
    json!({
        "guild_id": "10", "id": "94", "entity_type": 3, "privacy_level": 2, "status": 1,
        "channel_id": null, "name": "Tournament", "description": "Doors open soon",
        "entity_metadata": {"location": "Venue"}, "creator_id": "42", "user_count": 7,
        "recurrence_rule": {"excluded": true}, "image": "excluded",
        "scheduled_start_time": "2026-11-21T15:00:00.123456+02:00",
        "scheduled_end_time": "2026-11-21T17:00:00+02:00"
    })
}

#[test]
fn terminal_updates_and_deletes_remove_the_event() {
    let removed = json!({"topic": "events", "op": "remove", "id": "94"});
    for status in [3, 4] {
        let mut input = event();
        input["status"] = json!(status);
        assert_eq!(operation("GUILD_SCHEDULED_EVENT_UPDATE", input), removed);
    }
    let delete = json!({"guild_id": "10", "id": "94"});
    assert_eq!(operation("GUILD_SCHEDULED_EVENT_DELETE", delete), removed);
}

#[test]
fn unknown_or_inconsistent_event_visibility_fails_closed() {
    for (field, value) in [
        ("status", json!(99)),
        ("privacy_level", json!(99)),
        ("entity_type", json!(99)),
        ("channel_id", json!("21")),
        ("entity_type", json!(2)),
    ] {
        let mut input = event();
        input[field] = value;
        assert!(matches!(
            project(GUILD_ID, &dispatch("GUILD_SCHEDULED_EVENT_UPDATE", input)),
            Err(ProjectionError::UnsupportedEvent)
        ));
    }
}

#[test]
fn unrelated_dispatches_are_not_projected_and_missing_scope_is_an_error() {
    for raw in [
        dispatch(
            "GUILD_MEMBER_UPDATE",
            json!({"guild_id": "11", "pending": "malformed"}),
        ),
        dispatch("GUILD_SCHEDULED_EVENT_CREATE", json!({"guild_id": "11"})),
        dispatch(
            "GUILD_SCHEDULED_EVENT_USER_ADD",
            json!({"guild_id": "10", "user_id": "42"}),
        ),
        r#"{"op":0,"t":"MESSAGE_CREATE","d":{"guild_id":"10","content":"not forwarded"}}"#.into(),
        r#"{"op": 11, "d": null}"#.into(),
        r#"{"op": 11, "t": "GUILD_MEMBER_ADD", "d": null}"#.into(),
        r#"{"op": 11, "t": 42, "d": null}"#.into(),
    ] {
        assert!(matches!(project(GUILD_ID, &raw), Ok(None)), "{raw}");
    }
    for raw in [
        r#"{"op":0,"d":{"guild_id":"10"}}"#.into(),
        r#"{"op":0,"t":null,"d":{"guild_id":"10"}}"#.into(),
        r#"{"op":0,"t":42,"d":{"guild_id":"10"}}"#.into(),
        r#"{"op":0,"t":{"GUILD_SCHEDULED_EVENT_DELETE":null},"d":{"guild_id":"10","id":"94"}}"#.into(),
        r#"[0,"GUILD_SCHEDULED_EVENT_DELETE",{"guild_id":"10","id":"94"}]"#.into(),
        dispatch("GUILD_MEMBER_REMOVE", json!({"user": {"id": "42"}})),
        dispatch("GUILD_SCHEDULED_EVENT_DELETE", json!(["10"])),
        r#"{"op":0,"t":"GUILD_SCHEDULED_EVENT_DELETE","d":{"guild_id":"11","guild_id":"10","id":"94"}}"#.into(),
        r#"{"op":0,"t":"GUILD_MEMBER_REMOVE","d":null}"#.into(),
    ] {
        assert!(matches!(
            project(GUILD_ID, &raw),
            Err(ProjectionError::MalformedDispatch)
        ));
    }
}
