//! Member-visible `Ref:` on interaction replies, against the local REST
//! double (never Discord): a flow that recorded a failure shows its
//! reference on every new reply, edit and follow-up; a successful flow and
//! updates of an existing message are unchanged.

#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use two_bot_core::{
    interaction_scope::{record_failure, run, FlowKind, FlowMeta},
    reference::Reference,
    router::replies::{InteractionReply, ReplyOperation},
};
use two_bot_discord::ActionExecutor;

const INTERACTION_ID: u64 = 1_445_123_456_789_012_345;

fn flow() -> FlowMeta {
    FlowMeta {
        source_id: INTERACTION_ID,
        guild_id: Some(1),
        kind: FlowKind::Slash,
        command: "lfg create".into(),
        command_static: Some("lfg"),
    }
}

fn content_of(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap();
    let data = if body.get("type").is_some() {
        &body["data"]
    } else {
        &body
    };
    data["content"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn router_followups_and_embed_edits_are_sanitized_and_decorated() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    let line = format!("-# Ref: {}", Reference::from_snowflake(INTERACTION_ID));
    let embed: twilight_model::channel::message::Embed =
        serde_json::from_value(json!({"type": "rich", "description": "Failed."})).unwrap();
    run(flow(), async {
        record_failure("test_failure");
        let token = "fixture-interaction-token";
        let edit = ReplyOperation::EditFollowup {
            message_id: 77,
            content: "@everyone edited".into(),
        };
        exec.execute_reply_operation(5555, INTERACTION_ID, token, edit)
            .await
            .unwrap();
        let followup = ReplyOperation::Followup(InteractionReply::new("@everyone new", true));
        exec.execute_reply_operation(5555, INTERACTION_ID, token, followup)
            .await
            .unwrap();
        exec.edit_interaction_response_embed(
            5555,
            token,
            &embed,
            two_bot_discord::LanePolicy::Receipt,
        )
        .await
        .unwrap();
        exec.edit_interaction_response_with_components(
            5555,
            token,
            "Board",
            &[],
            two_bot_discord::LanePolicy::FailFast,
        )
        .await
        .unwrap();
    })
    .await;
    let contents: Vec<String> = mock
        .requests()
        .iter()
        .map(|request| content_of(&request.body))
        .collect();
    assert_eq!(
        contents,
        vec![
            format!("@\u{200b}everyone edited\n{line}"),
            format!("@\u{200b}everyone new\n{line}"),
            line.clone(),
            "Board".to_owned(),
        ]
    );
    mock.shutdown().await;
}
