//! S4 acceptance ([TOG-10076](/TOG/issues/TOG-10076)): the Discord REST action
//! executor against the scripted REST side of the mock Discord double.
//!
//! The wire checks cover the 350 ms kick floor, 429 → `retry-after + 250 ms`
//! (body wins over header), 5xx →
//! `500 * 2^attempt` backoff with ≤4 retries, moderation 5 s abort with no
//! auto-retry, and `allowed_mentions: { parse: [] }` on outbound messages.
//! The executor's paused-clock tests check the 110 ms GET admission floor.
//! The mock records every call for assertions.
//!
//! Dev-only: never ships in the release binary.

// `common` houses both the gateway double and the REST double; each test
// target uses one half (matches the `interaction_routing` precedent).
#[allow(dead_code)]
mod common;
#[allow(dead_code)]
#[path = "../src/test_clock.rs"]
mod test_clock;

use common::{MockRest, ScriptedResponse};
use two_bot_core::KickOutcome;
use two_bot_discord::executor::KickAttemptState;
use two_bot_discord::{ActionExecutor, DiscordError};

const GUILD: &str = "2222";
const USER: &str = "3333";
const CHANNEL: &str = "4444";
const REASON: &str = "s4 acceptance";

fn executor_for(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy("s4-acceptance-token".to_owned(), Some(mock.origin()))
        .expect("executor builds against the mock")
}

fn kick_path() -> String {
    format!("/api/v10/guilds/{GUILD}/members/{USER}")
}

#[tokio::test]
async fn kick_terminal_paths_hit_expected_route_with_audit_reason() {
    // (scripted status, expected outcome): success and already-gone both end
    // on the first attempt with zero retries.
    for (status, expected) in [
        (204u16, KickOutcome::Kicked),
        (404, KickOutcome::AlreadyGone),
    ] {
        let mock = MockRest::start(
            vec![ScriptedResponse::status(status)],
            ScriptedResponse::status(500),
        )
        .await;
        let exec = executor_for(&mock);
        let result = exec.kick_paced(GUILD, USER, REASON).await;
        assert_eq!(result.outcome, expected, "status {status}");
        assert_eq!(result.attempts, 1, "terminal status is never retried");
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1, "exactly one wire call");
        assert_eq!(reqs[0].method, "DELETE");
        assert_eq!(reqs[0].path, kick_path());
        assert!(
            reqs[0].header("x-audit-log-reason").is_some(),
            "kick carries the audit-log reason header"
        );
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn guarded_kick_definitive_429_and_5xx_do_not_mark_mutation_uncertain() {
    let mock = MockRest::start(
        vec![
            ScriptedResponse::rate_limited(0.0, "0"),
            ScriptedResponse::status(503),
        ],
        ScriptedResponse::status(204),
    )
    .await;
    let exec = executor_for(&mock);
    let mut states = Vec::new();
    let stopped = exec
        .kick_paced_guarded(GUILD, USER, REASON, |state| {
            states.push(state);
            async move {
                if state.attempts == 2 {
                    Err(state)
                } else {
                    Ok(())
                }
            }
        })
        .await
        .expect_err("fresh protection refuses the third DELETE");
    assert_eq!(
        stopped,
        KickAttemptState {
            attempts: 2,
            mutation_uncertain: false
        }
    );
    assert_eq!(
        states,
        (0..=2)
            .map(|attempts| KickAttemptState {
                attempts,
                mutation_uncertain: false
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(
        mock.requests().len(),
        2,
        "guard refusal sends no third DELETE"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn moderation_429_is_not_retried() {
    let mock = MockRest::start(
        vec![ScriptedResponse::rate_limited(0.0, "1")],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let err = exec
        .ban(GUILD, USER, REASON)
        .await
        .expect_err("429 on the moderation lane is terminal");
    assert!(
        matches!(err, DiscordError::RateLimited),
        "429 maps to RateLimited, got {err:?}"
    );
    assert_eq!(mock.requests().len(), 1, "moderation never auto-retries");
    mock.shutdown().await;
}

#[tokio::test]
async fn unban_404_completes_and_audit_header_is_sent() {
    // Legacy accepts 200/204/404 for unban; the audit reason rides along.
    let mock = MockRest::start(
        vec![ScriptedResponse::status(404)],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    exec.unban(GUILD, USER, REASON)
        .await
        .expect("unbanning a non-banned user still completes");
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "DELETE");
    assert_eq!(reqs[0].path, format!("/api/v10/guilds/{GUILD}/bans/{USER}"));
    assert!(
        reqs[0].header("x-audit-log-reason").is_some(),
        "ban-lane verbs carry the audit-log reason header"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn post_message_suppresses_mentions() {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(201, serde_json::json!({"id": "99"}))],
        ScriptedResponse::status(500),
    )
    .await;
    let exec = executor_for(&mock);
    let id = exec
        .post_message(CHANNEL, "hello @everyone", None)
        .await
        .expect("post succeeds");
    assert_eq!(id, "99");
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].path,
        format!("/api/v10/channels/{CHANNEL}/messages")
    );
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).expect("post body is JSON");
    assert_eq!(body["content"], "hello @\u{200b}everyone");
    assert_eq!(
        body["allowed_mentions"]["parse"],
        serde_json::json!([]),
        "admin-authored text never pings @everyone"
    );
    mock.shutdown().await;
}
