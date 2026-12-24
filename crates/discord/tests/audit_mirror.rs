//! TOG-10345: the `AuditMirror` adapter on `ActionExecutor` against the
//! scripted REST double. These tests pin the wire shape (enforced string
//! nonce, disabled mentions) and the `DiscordError` → `MirrorError`
//! classification the crash protocol depends on; the protocol itself is
//! exercised in the core service suite. Dev-only double, never a real token.

#[allow(dead_code)]
mod common;

use std::sync::Arc;

use common::{MockRest, ScriptedResponse};
use two_bot_core::audit::delivery_nonce;
use two_bot_core::audit_mirror::{AuditMirror, MirrorError};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, TokenKey,
};
use two_bot_discord::ActionExecutor;

#[path = "support/audit_history_evidence.rs"]
mod audit_history_evidence;

const CHANNEL: &str = "4444";
const GUILD: &str = "2222";
const BOT: &str = "9999";

fn executor_for(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy("s5-mirror-token".to_owned(), Some(mock.origin()))
        .expect("executor builds against the mock")
}

fn message_row(id: &str, author: &str, content: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "author": {"id": author}, "content": content})
}

#[tokio::test]
async fn post_mirror_sends_content_with_enforced_string_nonce() {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(
            200,
            serde_json::json!({"id": "1234"}),
        )],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let nonce = delivery_nonce(&mock.origin());
    let outcome = exec
        .post_mirror(CHANNEL, "audit-event:42; · something happened", &nonce)
        .await;
    assert_eq!(outcome, Ok("1234".to_owned()));
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "exactly one wire call");
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].path,
        format!("/api/v10/channels/{CHANNEL}/messages")
    );
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).expect("post body is JSON");
    assert_eq!(body["content"], "audit-event:42; · something happened");
    assert_eq!(body["nonce"], nonce, "nonce stays a string");
    assert_eq!(body["enforce_nonce"], true);
    assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
    let mentions: twilight_model::channel::message::AllowedMentions =
        serde_json::from_value(body["allowed_mentions"].clone()).unwrap();
    assert_eq!(
        mentions,
        twilight_model::channel::message::AllowedMentions::default(),
        "mentions are disabled on the wire"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn post_mirror_classifies_each_discord_failure() {
    for (status, check) in [
        (403u16, "rejected"),
        (429, "rate-limited"),
        (500, "uncertain"),
    ] {
        let mock = MockRest::start(
            vec![ScriptedResponse::status(status)],
            ScriptedResponse::status(500),
        )
        .await;
        let exec = executor_for(&mock);
        let outcome = exec
            .post_mirror(CHANNEL, "x", &delivery_nonce(&mock.origin()))
            .await;
        match (check, outcome) {
            ("rejected", Err(MirrorError::Rejected(_)))
            | ("rate-limited", Err(MirrorError::RateLimited))
            | ("uncertain", Err(MirrorError::Uncertain(_))) => {}
            (_, other) => panic!("status {status} produced {other:?}"),
        }
        mock.shutdown().await;
    }
}

/// A send lane that never admits a call.
#[derive(Debug)]
struct Refusing(TokenKey, AdmissionError);

impl SendAdmission for Refusing {
    fn token_key(&self) -> &TokenKey {
        &self.0
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async { Err(self.1) })
    }
}

/// Such a post never reached Discord, so it may be sent later.
#[tokio::test]
async fn a_post_that_the_send_lane_refuses_was_not_sent() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    for refusal in [AdmissionError::Blocked, AdmissionError::Storage] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
        let token = "s5-mirror-token";
        let lane = Refusing(TokenKey::for_bot_token(token).unwrap(), refusal);
        let origin = Some(mock.origin());
        let exec = ActionExecutor::with_admission(token.to_owned(), origin, Arc::new(lane));
        let outcome = exec
            .unwrap()
            .post_mirror(CHANNEL, "x", &delivery_nonce(&mock.origin()))
            .await;
        assert_eq!(outcome, Err(MirrorError::Rejected(refusal.to_string())));
        assert_eq!(mock.requests().len(), 0);
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn channel_document_extracts_guild_and_everyone_overwrite() {
    let doc = serde_json::json!({
        "id": CHANNEL,
        "guild_id": GUILD,
        "name": "audit-log",
        "permission_overwrites": [
            {"id": "7777", "type": 1, "allow": "3072", "deny": "0"},
            {"id": GUILD, "type": 0, "allow": "0", "deny": "1024"}
        ]
    });
    let mock = MockRest::start(
        vec![ScriptedResponse::json(200, doc)],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let channel = exec
        .channel_document(CHANNEL)
        .await
        .expect("document parses");
    assert_eq!(channel.guild_id, GUILD);
    let everyone = channel.everyone.expect("@everyone row is found");
    assert_eq!(everyone.allow, "0");
    assert_eq!(everyone.deny, "1024");
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, format!("/api/v10/channels/{CHANNEL}"));
    mock.shutdown().await;
}

#[tokio::test]
async fn channel_document_missing_guild_and_overwrites_degrades_not_refuses() {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(
            200,
            serde_json::json!({"id": CHANNEL, "name": "dm-ish"}),
        )],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let channel = exec
        .channel_document(CHANNEL)
        .await
        .expect("sparse document parses");
    assert_eq!(channel.guild_id, "");
    assert!(channel.everyone.is_none());
    mock.shutdown().await;
}

#[tokio::test]
async fn channel_document_distinguishes_unreadable_evidence_from_refusal() {
    for body in [
        serde_json::json!({"id": CHANNEL, "guild_id": GUILD, "permission_overwrites": "nope"}),
        serde_json::json!({"id": CHANNEL, "guild_id": GUILD, "permission_overwrites": [42]}),
        serde_json::json!([1, 2, 3]),
    ] {
        let mock = MockRest::start(
            vec![ScriptedResponse::json(200, body)],
            ScriptedResponse::status(500),
        )
        .await;
        let exec = executor_for(&mock);
        let outcome = exec.channel_document(CHANNEL).await;
        assert!(
            matches!(outcome, Err(MirrorError::Uncertain(_))),
            "malformed document produced {outcome:?}"
        );
        mock.shutdown().await;
    }
    let mock = MockRest::start(
        vec![ScriptedResponse::status(404)],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let outcome = exec.channel_document(CHANNEL).await;
    assert!(
        matches!(outcome, Err(MirrorError::Rejected(_))),
        "404 produced {outcome:?}"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn channel_history_malformed_evidence_is_uncertain() {
    for bad_index in [0, 49, 99] {
        let mut page: Vec<_> = (201..=300)
            .rev()
            .map(|id| message_row(&id.to_string(), BOT, "unrelated"))
            .collect();
        page[bad_index] = serde_json::json!({"id": "250"});
        let mock = MockRest::start(
            vec![ScriptedResponse::json(200, serde_json::json!(page))],
            ScriptedResponse::status(500),
        )
        .await;
        let outcome = executor_for(&mock)
            .channel_history(CHANNEL, None, 100)
            .await;
        assert!(
            matches!(outcome, Err(MirrorError::Uncertain(_))),
            "malformed row {bad_index} must not shorten a full page: {outcome:?}"
        );
        mock.shutdown().await;
    }
    for body in [
        serde_json::json!({"not": "an array"}),
        serde_json::json!([message_row("not-a-snowflake", BOT, "x")]),
    ] {
        let mock = MockRest::start(
            vec![ScriptedResponse::json(200, body)],
            ScriptedResponse::status(500),
        )
        .await;
        let outcome = executor_for(&mock)
            .channel_history(CHANNEL, None, 100)
            .await;
        assert!(
            matches!(outcome, Err(MirrorError::Uncertain(_))),
            "unreadable history produced {outcome:?}"
        );
        mock.shutdown().await;
    }
}
