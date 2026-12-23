//! Custom-command bootstrap metadata reads over the shared REST executor.
//! All traffic stays on the existing loopback-only MockRest; no gateway,
//! database, live Discord, or command publication is involved.

#[allow(dead_code)]
mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use common::{MockRest, ScriptedResponse, APP_ID, GUILD_ID};
use serde_json::json;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};
use two_bot_discord::{ActionExecutor, DiscordError};

const APPLICATION_PATH: &str = "/api/v10/applications/@me";
const GUILD_PATH: &str = "/api/v10/guilds/2222";

fn executor_for(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy("bootstrap-test-token".to_owned(), Some(mock.origin()))
        .expect("executor builds against loopback")
}

fn assert_gets(mock: &MockRest, executor: &ActionExecutor, paths: &[&str]) {
    let requests = mock.requests();
    assert_eq!(requests.len(), paths.len(), "no retries or extra calls");
    assert_eq!(executor.requests(), paths.len() as u64);
    for (request, path) in requests.iter().zip(paths) {
        assert_eq!(request.method, "GET", "bootstrap never writes");
        assert_eq!(request.path, *path);
        assert!(request.body.is_empty(), "metadata reads have no body");
    }
}

fn malformed_response() -> ScriptedResponse {
    let mut response = ScriptedResponse::status(200);
    response.body = b"private-bootstrap-body-not-json".to_vec();
    response
}

#[tokio::test]
async fn invalid_or_absent_application_metadata_returns_only_a_fixed_error() {
    let mut responses = vec![ScriptedResponse::status(200), malformed_response()];
    responses.extend(
        [
            json!(null),
            json!([]),
            json!({}),
            json!({"id": null}),
            json!({"id": APP_ID}),
            json!({"id": true}),
            json!({"id": ""}),
            json!({"id": "0"}),
            json!({"id": "-1"}),
            json!({"id": "18446744073709551616"}),
            json!({"id": "private-application-metadata"}),
        ]
        .into_iter()
        .map(|doc| ScriptedResponse::json(200, doc)),
    );
    let count = responses.len();
    let mock = MockRest::start(responses, ScriptedResponse::status(500)).await;
    let executor = executor_for(&mock);

    for _ in 0..count {
        assert_eq!(
            executor.current_application_id().await.unwrap_err(),
            DiscordError::Rejected("invalid application metadata".to_owned()),
            "response content must never appear in the error"
        );
    }
    assert_gets(&mock, &executor, &vec![APPLICATION_PATH; count]);
    mock.shutdown().await;
}

/// Discord names the reason when the bot cannot see a server. Any other failure says
/// nothing about the server and must stop the start.
#[tokio::test]
async fn only_a_named_refusal_means_that_the_guild_is_not_visible() {
    let answers = [
        (403, json!({"code": 50001}), true),
        (404, json!({"code": 10004}), true),
        (403, json!({"code": 10004}), false),
        (404, json!({"code": 50001}), false),
        (403, json!({"code": 40333}), false),
        (404, json!({"message": "404: Not Found", "code": 0}), false),
        (403, json!(null), false),
        (500, json!({"code": 50001}), false),
        (200, json!({"code": 50001}), false),
    ];
    for (status, body, not_visible) in answers {
        let answer = ScriptedResponse::json(status, body.clone());
        let mock = MockRest::start(vec![answer], ScriptedResponse::status(500)).await;
        let executor = executor_for(&mock);
        let name = executor.guild_name(GUILD_ID).await;
        assert_eq!(name == Ok(None), not_visible, "{status} {body}: {name:?}");
        assert_eq!(name.is_ok(), not_visible, "{status} {body}: {name:?}");
        assert_gets(&mock, &executor, &[GUILD_PATH]);
        mock.shutdown().await;
    }
}

/// Whether the bot is still in a server may rest on this list, so it must be complete.
#[tokio::test]
async fn only_a_complete_list_names_the_servers_of_the_bot() {
    let full: Vec<_> = (1..=200).map(|id| json!({"id": id.to_string()})).collect();
    let two = json!([{"id": "2222"}, {"id": "3333", "unavailable": false}]);
    let answers = [
        (200, json!([]), Some(vec![])),
        (200, two, Some(vec![2222, 3333])),
        (200, json!(full[1..]), Some((2..=200).collect())),
        (200, json!(full), None),
        (
            200,
            json!([{"id": "2222"}, {"id": "3333", "unavailable": true}]),
            None,
        ),
        (200, json!([{"id": "2222"}, {"name": "no id"}]), None),
        (200, json!([{"id": "0"}]), None),
        (200, json!({"code": 50001}), None),
        (200, json!(null), None),
        (403, json!({"code": 50001}), None),
        (404, json!({"code": 10004}), None),
        (429, json!({"retry_after": 0.001}), None),
        (500, json!([]), None),
    ];
    for (status, body, servers) in answers {
        let answer = ScriptedResponse::json(status, body.clone());
        let mock = MockRest::start(vec![answer], ScriptedResponse::status(500)).await;
        let executor = executor_for(&mock);
        let listed = executor.servers().await.ok();
        assert_eq!(
            listed,
            servers.map(|ids| ids.into_iter().collect()),
            "{status} {body}"
        );
        assert_gets(&mock, &executor, &["/api/v10/users/@me/guilds?limit=200"]);
        mock.shutdown().await;
    }
}

const TOKEN: &str = "bootstrap-test-token";

/// A lane that refuses its first `blocked` admissions and then admits, the way
/// a held single-flight row clears once its holder completes.
#[derive(Debug)]
struct HeldThenFree {
    key: TokenKey,
    blocked: u32,
    calls: AtomicU32,
}

struct Release;

impl SendCompletion for Release {
    fn complete(
        self: Box<Self>,
        _cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for HeldThenFree {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let admitted = call >= self.blocked;
        Box::pin(async move {
            if admitted {
                Ok(AdmissionPermit::new(Box::new(Release)))
            } else {
                Err(AdmissionError::Blocked)
            }
        })
    }
}

fn governed_executor(mock: &MockRest, blocked: u32) -> (ActionExecutor, Arc<HeldThenFree>) {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let lane = Arc::new(HeldThenFree {
        key: TokenKey::for_bot_token(TOKEN).unwrap(),
        blocked,
        calls: AtomicU32::new(0),
    });
    let executor = ActionExecutor::with_admission(
        TOKEN.to_owned(),
        Some(mock.origin()),
        Arc::clone(&lane) as Arc<dyn SendAdmission>,
    )
    .expect("governed executor builds against loopback");
    (executor, lane)
}

#[tokio::test]
async fn boot_reads_wait_out_a_held_lane_instead_of_failing_the_gateway() {
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id": APP_ID.to_string()})),
            ScriptedResponse::json(200, json!({"id": GUILD_ID.to_string(), "name": "TWO"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let (executor, lane) = governed_executor(&mock, 3);

    assert_eq!(executor.current_application_id().await.unwrap(), APP_ID);
    let name = executor.guild_name(GUILD_ID).await.unwrap();
    assert_eq!(name.as_deref(), Some("TWO"));

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one wire request per read");
    assert_eq!(requests[0].path, APPLICATION_PATH);
    assert_eq!(requests[1].path, GUILD_PATH);
    assert_eq!(
        lane.calls.load(Ordering::SeqCst),
        5,
        "3 refused + 2 admitted"
    );
    mock.shutdown().await;
}

/// The first retention run asks for this list while other reads hold the lane.
#[tokio::test]
async fn the_server_list_waits_for_a_held_lane_but_not_for_long() {
    for (blocked, listed) in [(3, true), (u32::MAX, false)] {
        let mock = MockRest::start(
            vec![ScriptedResponse::json(200, json!([{"id": "2222"}]))],
            ScriptedResponse::status(500),
        )
        .await;
        let (executor, _) = governed_executor(&mock, blocked);
        let began = std::time::Instant::now();
        assert_eq!(executor.servers().await.is_ok(), listed);
        assert!(began.elapsed() < std::time::Duration::from_secs(7));
        assert_eq!(mock.requests().len(), usize::from(listed));
        mock.shutdown().await;
    }
}
