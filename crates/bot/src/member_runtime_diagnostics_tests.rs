//! Builder-owned coverage for the bounded authority diagnostic vocabulary.
#![cfg(test)]

use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use two_bot_discord::{
    ratelimit_guard::{GuardConfig, GuardError, RateLimitGuard},
    DiscordError,
};

struct AuthorityRest {
    executor: ActionExecutor,
    task: tokio::task::JoinHandle<()>,
}

impl AuthorityRest {
    async fn start(responses: Vec<(&'static str, u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let origin = format!("http://{}", listener.local_addr().expect("fixture address"));
        let task = tokio::spawn(async move {
            for (path, status, body) in responses {
                let (mut stream, _) = listener.accept().await.expect("fixture request");
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.expect("read request");
                    assert_ne!(n, 0, "complete request headers");
                    request.extend_from_slice(&buf[..n]);
                    assert!(request.len() <= 8192, "bounded fixture headers");
                }
                assert!(
                    String::from_utf8_lossy(&request).starts_with(&format!("GET {path} HTTP/1.1"))
                );
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("fixture response");
            }
        });
        // Synthetic 401s must latch only this fixture's guard, never the
        // process guard shared by unrelated REST and readiness tests.
        let guard = Arc::new(RateLimitGuard::new(GuardConfig::default()).expect("fixture guard"));
        Self {
            executor: ActionExecutor::with_proxy_and_guard(
                "fixture-only-token".into(),
                Some(origin),
                guard,
            )
            .expect("loopback executor"),
            task,
        }
    }
}

impl Drop for AuthorityRest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn diagnostic_guild() -> serde_json::Value {
    json!({"id":"2222", "owner_id":"99", "roles":[
        {"id":"2222", "position":0, "permissions":"0"},
        {"id":"101", "position":50, "permissions":"6"},
        {"id":"103", "position":100, "permissions":"8"}
    ]})
}

fn diagnostic_execution() -> MemberExecution {
    MemberExecution {
        action: ModerationAction::Warn,
        guild_id: "2222".into(),
        actor: ModerationActor {
            user_id: "88".into(),
            role_ids: vec![],
            highest_role_position: 0,
            permissions: 0,
        },
        target: Some(ModerationTarget {
            user_id: "3333".into(),
            role_ids: vec![],
            highest_role_position: 0,
            is_bot: false,
            is_guild_owner: false,
        }),
        bot_highest_role_position: 0,
        reason: "fixture reason".into(),
        duration_seconds: None,
        request_id: "fixture-request".into(),
        idempotency_key: "fixture-key".into(),
    }
}

#[tokio::test]
async fn current_authority_maps_absent_actor_and_bot_membership_to_fixed_causes() {
    // The invoker left between the interaction and the authority refresh.
    let rest = AuthorityRest::start(vec![
        ("/api/v10/guilds/2222", 200, diagnostic_guild().to_string()),
        ("/api/v10/guilds/2222/members/88", 404, "{}".to_string()),
    ])
    .await;
    match current_authority(&rest.executor, &diagnostic_execution(), "4444").await {
        Err(AuthorityError::Unavailable(cause)) => {
            assert_eq!(cause, AuthorityCause::MalformedRoles)
        }
        _ => panic!("absent actor must refuse as malformed_roles"),
    }
    // The bot was removed from the guild while /users/@me still answers.
    let rest = AuthorityRest::start(vec![
        ("/api/v10/guilds/2222", 200, diagnostic_guild().to_string()),
        (
            "/api/v10/guilds/2222/members/88",
            200,
            json!({"user":{"id":"88"}, "roles":["101"]}).to_string(),
        ),
        (
            "/api/v10/guilds/2222/members/3333",
            200,
            json!({"user":{"id":"3333"}, "roles":[]}).to_string(),
        ),
        ("/api/v10/guilds/2222/members/4444", 404, "{}".to_string()),
    ])
    .await;
    match current_authority(&rest.executor, &diagnostic_execution(), "4444").await {
        Err(AuthorityError::Unavailable(cause)) => {
            assert_eq!(cause, AuthorityCause::UnknownBot)
        }
        _ => panic!("absent bot must refuse as unknown_bot"),
    }
}

#[tokio::test]
async fn guild_reads_attribute_missing_mismatched_and_malformed_evidence() {
    let mut bodies = vec![
        (404, "{}".into(), AuthorityCause::MalformedRoles),
        (
            200,
            "not JSON: hostile sentinel".into(),
            AuthorityCause::MalformedRoles,
        ),
        (
            200,
            json!({"id":"9999"}).to_string(),
            AuthorityCause::GuildMismatch,
        ),
        (200, "{}".into(), AuthorityCause::GuildMismatch),
    ];
    for (field, value) in [
        ("owner_id", json!("0")),
        ("roles", json!(null)),
        (
            "roles",
            json!([{"id":"0", "position":0, "permissions":"0"}]),
        ),
        (
            "roles",
            json!([{"id":"2222", "position":-1, "permissions":"0"}]),
        ),
        (
            "roles",
            json!([{"id":"2222", "position":0, "permissions":null}]),
        ),
        (
            "roles",
            json!([{"id":"2222", "position":0, "permissions":"hostile sentinel"}]),
        ),
        (
            "roles",
            json!([
                {"id":"2222", "position":0, "permissions":"0"},
                {"id":"2222", "position":1, "permissions":"0"}
            ]),
        ),
        ("roles", json!([])),
    ] {
        let mut body = diagnostic_guild();
        body[field] = value;
        bodies.push((200, body.to_string(), AuthorityCause::MalformedRoles));
    }
    for (status, body, expected) in bodies {
        let rest = AuthorityRest::start(vec![("/api/v10/guilds/2222", status, body)]).await;
        assert!(
            matches!(guild_facts(&rest.executor, "2222").await, Err(cause) if cause == expected)
        );
    }
}

#[test]
fn authority_read_errors_keep_fixed_causes_without_echoing_details() {
    for (error, expected) in [
        (
            DiscordError::Rejected("Discord refused the request with 403".into()),
            AuthorityCause::Discord403,
        ),
        (DiscordError::Timeout, AuthorityCause::Transport),
        (
            DiscordError::Unavailable("Discord returned 503".into()),
            AuthorityCause::Transport,
        ),
        (DiscordError::RateLimited, AuthorityCause::Transport),
        (
            DiscordError::Guard(GuardError::CircuitOpen),
            AuthorityCause::Transport,
        ),
        (
            DiscordError::Unavailable("invalid JSON response".into()),
            AuthorityCause::MalformedRoles,
        ),
        (
            DiscordError::Rejected("Discord refused the request with 401".into()),
            AuthorityCause::Transport,
        ),
        (
            DiscordError::Unavailable("hostile body contains 403\nsecret sentinel".into()),
            AuthorityCause::Transport,
        ),
        (
            DiscordError::Rejected("untrusted detail contains 403".into()),
            AuthorityCause::Transport,
        ),
    ] {
        assert_eq!(AuthorityCause::from_read(&error), expected);
        assert!(!expected.token().contains("sentinel"));
    }
}

#[test]
fn hostile_member_evidence_has_only_the_malformed_roles_cause() {
    for body in [
        json!(null),
        json!({"user": {"id": "88"}, "roles": ["0"]}),
        json!({"user": {"id": "88"}, "roles": [42]}),
        json!({"user": {"id": "88"}, "roles": ["01"]}),
        json!({"user": {"id": "88"}, "roles": ["hostile\nsecret sentinel"]}),
        json!({"user": {"id": "88", "bot": "true"}, "roles": []}),
        json!({"user": {"id": "99"}, "roles": []}),
        json!({"user": {"id": "88"}, "roles": {"101": true}}),
    ] {
        assert_eq!(
            parse_member(&body, "88"),
            Err(AuthorityCause::MalformedRoles)
        );
    }
}
