//! Outbound safety acceptance against the local REST double, never Discord.

#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use twilight_model::channel::message::AllowedMentions;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use two_bot_core::message_safety::{render_template, text_len, CONTENT_LIMIT};
use two_bot_discord::{ActionExecutor, ChannelCall, DiscordError};

const INJECTION: &str = "@everyone @here <@&123> <@456>";

fn assert_safe(body: &Value) {
    // Twilight omits empty roles/users and false replied_user when serializing.
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    let mentions: AllowedMentions =
        serde_json::from_value(body["allowed_mentions"].clone()).unwrap();
    assert_eq!(mentions, AllowedMentions::default());
    if let Some(text) = body["content"].as_str() {
        assert!(text_len(text) <= CONTENT_LIMIT);
        assert!(!text.contains("@everyone"));
        assert!(!text.contains("@here"));
    }
}

fn sends_message(call: &ChannelCall) -> bool {
    match call {
        ChannelCall::PostMessage { .. } => true,
        ChannelCall::Purge { .. }
        | ChannelCall::Slowmode { .. }
        | ChannelCall::PutOverwrite { .. }
        | ChannelCall::DeleteOverwrite { .. }
        | ChannelCall::DeleteMessage { .. } => false,
    }
}

#[tokio::test]
async fn every_message_sending_action_carries_explicit_mention_policy() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    exec.post_message(
        "4444",
        INJECTION,
        None,
        two_bot_discord::LanePolicy::FailFast,
    )
    .await
    .unwrap();
    exec.post_message(
        "4444",
        INJECTION,
        Some(42),
        two_bot_discord::LanePolicy::FailFast,
    )
    .await
    .unwrap();
    for nonce in [None, Some("43".to_owned()), Some("oa_fixture".to_owned())] {
        let call = ChannelCall::PostMessage {
            channel_id: "4444".to_owned(),
            content: INJECTION.to_owned(),
            nonce,
        };
        assert!(sends_message(&call));
        exec.execute_channel(&call).await.unwrap();
    }
    for kind in [
        InteractionResponseType::ChannelMessageWithSource,
        InteractionResponseType::DeferredChannelMessageWithSource,
        InteractionResponseType::UpdateMessage,
    ] {
        let response = InteractionResponse {
            kind,
            data: Some(InteractionResponseData {
                content: Some(INJECTION.to_owned()),
                allowed_mentions: Some(
                    serde_json::from_value(json!({
                        "parse": ["everyone", "roles", "users"],
                        "roles": ["123"], "users": ["456"], "replied_user": true,
                    }))
                    .unwrap(),
                ),
                ..Default::default()
            }),
        };
        exec.answer_interaction(
            5555,
            "fixture-interaction-token",
            &response,
            two_bot_discord::LanePolicy::FailFast,
        )
        .await
        .unwrap();
    }
    exec.edit_interaction_response(
        5555,
        "fixture-interaction-token",
        INJECTION,
        two_bot_discord::LanePolicy::FailFast,
    )
    .await
    .unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 9);
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_safe(if body.get("type").is_some() {
            &body["data"]
        } else {
            &body
        });
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn unsendable_creates_are_rejected_after_rendering_without_http() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let exec = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(mock.origin())).unwrap();
    for text in [
        "",
        "\u{200b}",
        "\u{200c}",
        "\u{feff}",
        " \u{200b}\u{200c}\u{feff}\n",
    ] {
        for body in [
            text.to_owned(),
            render_template("{body}", &[("body", text)]),
        ] {
            assert!(two_bot_core::validate_body(&body).is_err());
            assert!(matches!(
                exec.post_message("4444", &body, None, two_bot_discord::LanePolicy::FailFast)
                    .await,
                Err(DiscordError::Rejected(_))
            ));
            let call = ChannelCall::PostMessage {
                channel_id: "4444".to_owned(),
                content: body.clone(),
                nonce: Some("oa_fixture".to_owned()),
            };
            assert!(matches!(
                exec.execute_channel(&call).await,
                Err(DiscordError::Rejected(_))
            ));
            let response = InteractionResponse {
                kind: InteractionResponseType::ChannelMessageWithSource,
                data: Some(InteractionResponseData {
                    content: Some(body),
                    ..Default::default()
                }),
            };
            assert!(matches!(
                exec.answer_interaction(
                    5555,
                    "fixture-interaction-token",
                    &response,
                    two_bot_discord::LanePolicy::FailFast,
                )
                .await,
                Err(DiscordError::Rejected(_))
            ));
        }
    }
    let response: InteractionResponse = serde_json::from_value(json!({
        "type": 4, "data": {"content": "\u{200b}".repeat(1999) + "😀", "embeds": [{"type": "rich", "description": "\u{feff}"}]},
    })).unwrap();
    assert!(matches!(
        exec.answer_interaction(
            5555,
            "fixture-interaction-token",
            &response,
            two_bot_discord::LanePolicy::FailFast,
        )
        .await,
        Err(DiscordError::Rejected(_))
    ));
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}
