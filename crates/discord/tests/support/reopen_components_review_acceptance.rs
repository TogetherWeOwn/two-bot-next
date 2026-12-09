//! Protected adapter regressions: pre-wire contention and the admitted
//! exchange share one deadline; a 200 without a valid receipt is uncertain.
//! Uses the real component editor and retry wrapper against loopback HTTP.
#![cfg(test)]

use super::{executor_for, MockRest, ScriptedResponse};
use serde_json::{json, Value};
use two_bot_core::onboarding::PickerKind;
use two_bot_discord::onboarding_messages::picker_components;
use two_bot_discord::DiscordError;

async fn component_receipt(response: ScriptedResponse, retry: bool) -> Result<(), DiscordError> {
    let mock = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
    let executor = executor_for(&mock);
    let components = picker_components(Some(PickerKind::Games), &[], &[]);
    let result = if retry {
        executor
            .edit_interaction_response_with_components_and_blocked_retry(
                1234,
                "synthetic-component-token",
                "Open your picker",
                &components,
            )
            .await
    } else {
        executor
            .edit_interaction_response_with_components(
                1234,
                "synthetic-component-token",
                "Open your picker",
                &components,
            )
            .await
    };
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "an accepted PATCH is never retried");
    assert_eq!(executor.requests(), 1, "one wire attempt on either adapter");
    assert_eq!(requests[0].method, "PATCH");
    assert_eq!(
        requests[0].path,
        "/api/v10/webhooks/1234/synthetic-component-token/messages/@original"
    );
    assert!(requests[0].header("authorization").is_none());
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["content"], "Open your picker");
    assert_eq!(
        body["components"],
        serde_json::to_value(&components).unwrap()
    );
    assert_eq!(
        body["allowed_mentions"],
        json!({"parse":[],"users":[],"roles":[],"replied_user":false})
    );
    mock.shutdown().await;
    result
}

async fn reject_receipt(body: Value, retry: bool) {
    assert_eq!(
        component_receipt(ScriptedResponse::json(200, body.clone()), retry).await,
        Err(DiscordError::Unavailable(
            "invalid mutation receipt id".into()
        )),
        "HTTP 200 is not a receipt: {body} (retry wrapper: {retry})"
    );
}

#[tokio::test]
async fn reopen_component_direct_rejects_malformed_string_receipt_ids() {
    for id in ["", "not-an-id", "-1", "1.5", "18446744073709551616"] {
        reject_receipt(json!({"id":id}), false).await;
    }
}

#[tokio::test]
async fn reopen_component_malformed_json_is_uncertain_and_not_retried() {
    for retry in [false, true] {
        let mut response = ScriptedResponse::status(200);
        response.body = b"{".to_vec();
        assert_eq!(
            component_receipt(response, retry).await,
            Err(DiscordError::Unavailable("invalid mutation receipt".into()))
        );
    }
}
