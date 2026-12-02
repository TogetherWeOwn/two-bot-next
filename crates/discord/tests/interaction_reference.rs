//! Member-visible `Ref:` on interaction replies, against the local REST
//! double (never Discord): a flow that recorded a failure shows its
//! reference on every new reply, edit and follow-up; a successful flow and
//! updates of an existing message are unchanged.

#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use two_bot_core::{
    interaction_scope::{record_failure, run, FlowKind, FlowMeta},
    message_safety::{text_len, CONTENT_LIMIT},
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

fn message(kind: InteractionResponseType, content: &str) -> InteractionResponse {
    InteractionResponse {
        kind,
        data: Some(InteractionResponseData {
            content: Some(content.to_owned()),
            ..Default::default()
        }),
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
async fn failed_flow_replies_show_the_reference_and_successful_ones_do_not() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    let line = format!("-# Ref: {}", Reference::from_snowflake(INTERACTION_ID));

    // Outside any flow and on a flow's success path: byte-for-byte unchanged.
    exec.answer_interaction(
        INTERACTION_ID,
        "fixture-interaction-token",
        &message(InteractionResponseType::ChannelMessageWithSource, "Saved."),
    )
    .await
    .unwrap();
    run(flow(), async {
        exec.edit_interaction_response(5555, "fixture-interaction-token", "Saved.")
            .await
            .unwrap();
    })
    .await;

    run(flow(), async {
        record_failure("test_failure");
        exec.answer_interaction(
            INTERACTION_ID,
            "fixture-interaction-token",
            &message(
                InteractionResponseType::ChannelMessageWithSource,
                "LFG operation failed; check the saved state before retrying.",
            ),
        )
        .await
        .unwrap();
        exec.edit_interaction_response(5555, "fixture-interaction-token", "Could not save.")
            .await
            .unwrap();
        exec.execute_reply_operation(
            5555,
            INTERACTION_ID,
            "fixture-interaction-token",
            ReplyOperation::Followup(InteractionReply::new("Still failing.", true)),
        )
        .await
        .unwrap();
        // An update of the component's (often public) message is not a new
        // reply and is never decorated.
        exec.answer_interaction(
            INTERACTION_ID,
            "fixture-interaction-token",
            &message(InteractionResponseType::UpdateMessage, "Board"),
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
            "Saved.".to_owned(),
            "Saved.".to_owned(),
            format!("LFG operation failed; check the saved state before retrying.\n{line}"),
            format!("Could not save.\n{line}"),
            format!("Still failing.\n{line}"),
            "Board".to_owned(),
        ]
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn reference_follows_sanitization_and_keeps_the_content_ceiling() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    let line = format!("-# Ref: {}", Reference::from_snowflake(INTERACTION_ID));
    // Near the ceiling, with mention markup and wide characters.
    let body = format!("@everyone <@456> {}", "😀".repeat(995));
    run(flow(), async {
        record_failure("test_failure");
        exec.answer_interaction(
            INTERACTION_ID,
            "fixture-interaction-token",
            &message(InteractionResponseType::ChannelMessageWithSource, &body),
        )
        .await
        .unwrap();
        exec.edit_interaction_response(5555, "fixture-interaction-token", &body)
            .await
            .unwrap();
        // Raw-text original edits: the deferred finish and the router edit.
        exec.finish_interaction(5555, "fixture-interaction-token", &body)
            .await
            .unwrap();
        let edit = ReplyOperation::EditOriginal {
            content: body.clone(),
        };
        exec.execute_reply_operation(5555, INTERACTION_ID, "fixture-interaction-token", edit)
            .await
            .unwrap();
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for request in requests {
        let content = content_of(&request.body);
        assert!(content.ends_with(&format!("\n{line}")), "{content:?}");
        assert_eq!(content.matches("Ref:").count(), 1, "{content:?}");
        assert!(
            text_len(&content) <= CONTENT_LIMIT,
            "{}",
            text_len(&content)
        );
        // Sanitization ran first: the mention is neutralized, and the body
        // (not the reference) was shortened to make room.
        assert!(!content.contains("@everyone"), "{content:?}");
        assert!(content.starts_with("@\u{200b}everyone"), "{content:?}");
    }
    mock.shutdown().await;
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
        exec.edit_interaction_response_embed_with_blocked_retry(5555, token, &embed)
            .await
            .unwrap();
        // A component edit may rewrite a live deferred-update message.
        exec.edit_interaction_response_with_components(5555, token, "Board", &[])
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

#[tokio::test]
async fn a_failed_router_handler_shows_exactly_one_reference() {
    use two_bot_core::router::replies::{run_handler, ReplyPolicy};
    use two_bot_discord::interactions::InteractionReplyTransport;
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    let interaction: twilight_model::application::interaction::Interaction =
        serde_json::from_value(json!({
            "id": INTERACTION_ID.to_string(), "application_id": "1111", "type": 2,
            "token": "fixture-interaction-token", "version": 1,
            "attachment_size_limit": 10485760, "guild_id": "2222",
            "channel": {"id": "4444", "type": 0, "name": "commands"},
            "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
            "data": {"id": "5555", "name": "lfg", "type": 1},
        }))
        .unwrap();
    let transport = InteractionReplyTransport::new(&exec, &interaction);
    run(flow(), async {
        run_handler(&transport, ReplyPolicy::default(), true, |_| async {
            record_failure("handler_saw_error");
            Err::<InteractionReply, _>("boom")
        })
        .await
        .unwrap();
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let content = content_of(&requests[0].body);
    let reference = Reference::from_snowflake(INTERACTION_ID).to_string();
    assert!(
        content.contains(&format!("(ref {reference})")),
        "{content:?}"
    );
    // The flow's own reference, once: no random fallback and no second line.
    assert_eq!(content.matches("(ref ").count(), 1, "{content:?}");
    assert!(!content.contains("Ref:"), "{content:?}");
    mock.shutdown().await;
}
