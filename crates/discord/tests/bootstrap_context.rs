//! Custom-command bootstrap metadata reads over the shared REST executor.
//! All traffic stays on the existing loopback-only MockRest; no gateway,
//! database, live Discord, or command publication is involved.
//! Also: a lookup about the bot's servers must not cost other calls their turn.

#[allow(dead_code)]
mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockRest, ScriptedResponse, APP_ID, GUILD_ID};
use serde_json::{json, Value};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};
use two_bot_discord::{
    executor::{TicketChannelRequest, TicketMessage},
    ActionExecutor, DiscordError,
};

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
        let began = Instant::now();
        assert_eq!(executor.servers().await.is_ok(), listed);
        assert!(began.elapsed() < Duration::from_secs(7));
        assert_eq!(mock.requests().len(), usize::from(listed));
        mock.shutdown().await;
    }
}

/// One call at a time, like the real lane: it is taken until its holder completes.
#[derive(Debug)]
struct OneAtATime {
    key: TokenKey,
    taken: Arc<AtomicBool>,
}

struct GiveBack(Arc<AtomicBool>);

impl SendCompletion for GiveBack {
    fn complete(
        self: Box<Self>,
        _cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        self.0.store(false, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for OneAtATime {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let blocked = self.taken.swap(true, Ordering::SeqCst);
        Box::pin(async move {
            if blocked {
                return Err(AdmissionError::Blocked);
            }
            Ok(AdmissionPermit::new(Box::new(GiveBack(self.taken.clone()))))
        })
    }
}

const LIST: &str = "/api/v10/users/@me/guilds?limit=200";
const CREATE: &str = "/api/v10/guilds/2222/channels";
const NOTICE: &str = "/api/v10/channels/600/messages";

/// Discord answers a lookup after `delay` and everything else at once.
async fn slow_about_servers(delay: Duration) -> MockRest {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    MockRest::with_responder(move |request| match request.path.as_str() {
        LIST => ScriptedResponse::json(200, json!([{"id": "2222"}])).delayed(delay),
        GUILD_PATH => ScriptedResponse::json(404, json!({"code": 10004})).delayed(delay),
        CREATE => {
            let asked: Value = serde_json::from_slice(&request.body).unwrap();
            let channel = json!({"id": "600", "guild_id": "2222", "type": 0, "parent_id": "200",
                "topic": asked["topic"], "permission_overwrites": asked["permission_overwrites"]});
            ScriptedResponse::json(201, channel)
        }
        NOTICE => ScriptedResponse::json(200, json!({"id": "700"})),
        _ => ScriptedResponse::json(200, json!({"id": "4444", "type": 0})),
    })
    .await
}

/// Two clients of one process, as in the bot: the lookups and the tickets each have one.
fn two_clients(mock: &MockRest) -> (ActionExecutor, ActionExecutor, Arc<AtomicBool>) {
    let taken = Arc::new(AtomicBool::new(false));
    let client = || {
        let lane = Arc::new(OneAtATime {
            key: TokenKey::for_bot_token(TOKEN).unwrap(),
            taken: Arc::clone(&taken),
        });
        ActionExecutor::with_admission(TOKEN.to_owned(), Some(mock.origin()), lane).unwrap()
    };
    (client(), client(), taken)
}

async fn create(tickets: &ActionExecutor) -> Result<String, DiscordError> {
    tickets
        .create_ticket_channel(&TicketChannelRequest {
            guild_id: "2222",
            category_id: "200",
            staff_role_id: "300",
            bot_id: "400",
            opener_id: "500",
            username: "member",
            reservation_id: "reservation",
        })
        .await
}

async fn wait_for(mock: &MockRest, path: &str) {
    while !mock.requests().iter().any(|request| request.path == path) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A member opens a ticket while the bot asks about its servers. Discord may take
/// seconds to answer, or never do it. The ticket's call waits and is sent once.
#[tokio::test]
async fn a_lookup_does_not_cost_a_ticket_its_channel_or_its_first_message() {
    let mut failed = Vec::new();
    for delay in [Duration::from_secs(2), Duration::from_secs(60)] {
        for (lookup, call) in [(LIST, CREATE), (LIST, NOTICE), (GUILD_PATH, CREATE)] {
            let mock = slow_about_servers(delay).await;
            let (membership, tickets, _) = two_clients(&mock);
            let asked = async {
                match lookup {
                    LIST => membership.servers().await.is_ok(),
                    _ => membership.guild_name(GUILD_ID).await == Ok(None),
                }
            };
            let opening = async {
                wait_for(&mock, lookup).await;
                match call {
                    CREATE => create(&tickets).await,
                    _ => {
                        let claimed = TicketMessage::Claimed { staff_id: "300" };
                        tickets.post_ticket_message("600", claimed).await
                    }
                }
            };
            let (answered, sent) = tokio::join!(asked, opening);
            let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
            if sent.is_err() || paths != [lookup, call] {
                failed.push(format!("{lookup}, {delay:?}: {sent:?}, sent {paths:?}"));
            }
            assert_eq!(answered, delay < Duration::from_secs(5));
            mock.shutdown().await;
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Calls that a lookup kept waiting go one after another, and before the next lookup.
#[tokio::test]
async fn the_calls_that_waited_for_a_lookup_all_go_before_the_next_one() {
    let mock = slow_about_servers(Duration::from_secs(1)).await;
    let (membership, tickets, _) = two_clients(&mock);
    let lookups = async {
        membership.servers().await.unwrap();
        membership.guild_name(GUILD_ID).await.unwrap();
    };
    let calls = async {
        wait_for(&mock, LIST).await;
        tokio::join!(
            tickets.fetch_ticket_channel("4444"),
            tickets.fetch_ticket_channel("4444"),
            tickets.fetch_ticket_channel("4444"),
        )
    };
    let ((), (first, second, third)) = tokio::join!(lookups, calls);
    let sent = (first.is_ok(), second.is_ok(), third.is_ok());
    assert_eq!(sent, (true, true, true));
    let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
    let channel = "/api/v10/channels/4444";
    assert_eq!(paths, [LIST, channel, channel, channel, GUILD_PATH]);
    mock.shutdown().await;
}

/// Nothing else changes: any other holder of the lane still refuses a call at once.
#[tokio::test]
async fn a_lane_that_no_lookup_holds_still_refuses_at_once() {
    let mock = slow_about_servers(Duration::ZERO).await;
    let (membership, tickets, taken) = two_clients(&mock);
    membership.servers().await.unwrap();
    taken.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let refused = create(&tickets).await.unwrap_err();
    assert_eq!(refused.cause(), "admission_blocked");
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(mock.requests().len(), 1, "only the lookup was sent");
    mock.shutdown().await;
}
