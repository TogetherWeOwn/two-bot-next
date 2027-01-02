//! Custom-command bootstrap metadata reads over the shared REST executor.
//! All traffic stays on the existing loopback-only MockRest; no gateway,
//! database or live Discord is involved.
//! Also: a lookup about the bot's servers must not cost other calls their turn.

#[allow(dead_code)]
mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockRest, ScriptedResponse, APP_ID, GUILD_ID};
use serde_json::{json, Value};
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseType};
use two_bot_core::action_outcomes::KickOutcome;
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

const FIRST_PAGE: &str = "/guilds/2222/members?after=0&limit=1000";

#[tokio::test]
async fn job_read_waits_out_a_held_lane() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let (executor, _) = governed_executor(&mock, 6);
    let events = executor
        .get_job_json_by(
            "/guilds/2222/scheduled-events?with_user_count=true",
            executor.boot_lane_deadline(),
        )
        .await
        .unwrap();
    assert_eq!(events, Some((json!([]), 2)));
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn first_roster_page_waits_for_a_held_lane() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let (executor, _) = governed_executor(&mock, 6);
    let page = executor
        .get_job_json_once_by(FIRST_PAGE, executor.boot_lane_deadline())
        .await
        .unwrap();
    assert_eq!(page.unwrap().0, json!([]));
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn roster_waits_before_the_send_but_never_repeats_a_503() {
    let mock = MockRest::start(
        vec![ScriptedResponse::status(503)],
        ScriptedResponse::json(200, json!([])),
    )
    .await;
    let (executor, _) = governed_executor(&mock, 1);
    let error = executor
        .get_job_json_once_by(FIRST_PAGE, executor.boot_lane_deadline())
        .await
        .unwrap_err();
    assert_eq!(error.cause(), "unavailable");
    assert_eq!(mock.requests().len(), 1);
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

/// One call at a time, like the real lane: it is taken until its holder has given it back.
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
        Box::pin(async move {
            // The real lane writes to the database.
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.0.store(false, Ordering::SeqCst);
            Ok(())
        })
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
const MESSAGE: &str = "/api/v10/channels/44444444444444444/messages/66666666666666666";
/// The server, the member and the role of a role change. Its client takes only full-length ids.
const ROLE: [&str; 3] = [
    "22222222222222222",
    "55555555555555555",
    "33333333333333333",
];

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
        MESSAGE => ScriptedResponse::json(
            200,
            json!({"id": "66666666666666666", "channel_id": "44444444444444444"}),
        ),
        _ if request.method == "GET" => {
            ScriptedResponse::json(200, json!({"id": "4444", "type": 0}))
        }
        _ => ScriptedResponse::status(204),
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

#[tokio::test]
async fn a_waiting_first_page_lets_the_gateway_finish_its_lookups() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let (mock, gate) = MockRest::start_gated(
        vec![ScriptedResponse::json(
            200,
            json!({"id": APP_ID.to_string()}),
        )],
        ScriptedResponse::json(200, json!({"id": GUILD_ID.to_string(), "name": "TWO"})),
    )
    .await;
    let (gateway, jobs, _) = two_clients(&mock);
    let start = async {
        gateway.current_application_id().await.unwrap();
        gateway.guild_name(GUILD_ID).await.unwrap();
    };
    let page = async {
        gate.wait_for_request().await;
        let read = jobs.get_job_json_once_by(FIRST_PAGE, jobs.boot_lane_deadline());
        tokio::pin!(read);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut read)
            .await
            .is_err());
        gate.release();
        read.await.unwrap().unwrap();
    };
    tokio::join!(start, page);
    let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        [
            APPLICATION_PATH,
            GUILD_PATH,
            &format!("/api/v10{FIRST_PAGE}")
        ]
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn the_gateway_publishes_between_roster_pages() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let (mock, gate) = MockRest::start_gated(
        vec![ScriptedResponse::json(200, json!([]))],
        ScriptedResponse::json(200, json!([])),
    )
    .await;
    let (gateway, jobs, _) = two_clients(&mock);
    let scan = async {
        for after in [0, 1000, 2000] {
            let path = format!("/guilds/2222/members?limit=1000&after={after}");
            jobs.get_job_json_once_by(&path, jobs.boot_lane_deadline())
                .await
                .unwrap()
                .unwrap();
        }
    };
    let publish = async {
        gate.wait_for_request().await;
        gate.release();
        gateway
            .publish_guild_commands(APP_ID, GUILD_ID, &[])
            .await
            .unwrap();
    };
    tokio::join!(scan, publish);
    let methods: Vec<_> = mock.requests().into_iter().map(|r| r.method).collect();
    assert_eq!(methods, ["GET", "PUT", "GET", "GET"]);
    mock.shutdown().await;
}

async fn create(tickets: &ActionExecutor) -> Result<String, DiscordError> {
    tickets
        .create_ticket_channel(
            &TicketChannelRequest {
                guild_id: "2222",
                category_id: "200",
                staff_role_id: "300",
                bot_id: "400",
                opener_id: "500",
                username: "member",
                reservation_id: "reservation",
            },
            two_bot_discord::LanePolicy::FailFast,
        )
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
                        tickets
                            .post_ticket_message(
                                "600",
                                claimed,
                                two_bot_discord::LanePolicy::FailFast,
                            )
                            .await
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

/// A start reads its application and its server. A lookup can have the lane first. That wait
/// takes nothing from the read's own five seconds, and the read is sent once. It comes a
/// moment after the lookup, so its five seconds would end just after a silent one.
#[tokio::test]
async fn a_start_has_its_full_time_after_it_waited_for_a_lookup() {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let mut starts = Vec::new();
    for (lookup, read, works) in [
        (4_500, 800, true),
        (60_000, 200, true),
        (4_500, 4_500, true),
        (60_000, 60_000, false),
    ] {
        for path in [APPLICATION_PATH, GUILD_PATH] {
            let mock = MockRest::with_responder(move |request| {
                let (body, delay) = match request.path.as_str() {
                    LIST => (json!([]), lookup),
                    APPLICATION_PATH => (json!({"id": APP_ID.to_string()}), read),
                    _ => (json!({"id": GUILD_ID.to_string(), "name": "TWO"}), read),
                };
                ScriptedResponse::json(200, body).delayed(Duration::from_millis(delay))
            })
            .await;
            // A client takes a while to build, so they are all ready before the first lookup.
            let (membership, start, _) = two_clients(&mock);
            starts.push(async move {
                let reads = async {
                    wait_for(&mock, LIST).await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let began = Instant::now();
                    let error = match path {
                        APPLICATION_PATH => start.current_application_id().await.err(),
                        _ => start.guild_name(GUILD_ID).await.err(),
                    };
                    (error, began.elapsed())
                };
                let (_, (error, took)) = tokio::join!(membership.servers(), reads);
                let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
                mock.shutdown().await;
                let limit = Duration::from_millis(lookup.min(5_000) + read.min(5_000) + 900);
                let right = error.is_none() == works && took < limit && paths == [LIST, path];
                let case = format!("{lookup} ms, then {path} in {read} ms");
                (!right).then(|| format!("{case}: {error:?} after {took:?}, sent {paths:?}"))
            });
        }
    }
    let starts: tokio::task::JoinSet<_> = starts.into_iter().collect();
    let failed: Vec<_> = starts.join_all().await.into_iter().flatten().collect();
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
            tickets.fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast),
            tickets.fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast),
            tickets.fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast),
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

/// A write gives the lane back only once its answer is checked. The next call waits for that.
#[tokio::test]
async fn writes_that_waited_for_a_lookup_do_not_refuse_each_other() {
    let mock = slow_about_servers(Duration::from_secs(1)).await;
    let (membership, rest, _) = two_clients(&mock);
    let calls = async {
        wait_for(&mock, LIST).await;
        tokio::join!(
            rest.ban("2222", "500", "synthetic"),
            rest.kick_member("2222", "600", "synthetic"),
            rest.unban("2222", "700", "synthetic"),
        )
    };
    let (_, sent) = tokio::join!(membership.servers(), calls);
    assert_eq!(sent, (Ok(()), Ok(()), Ok(())));
    let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
    let [ban, kick, unban] =
        ["bans/500", "members/600", "bans/700"].map(|p| format!("{GUILD_PATH}/{p}"));
    assert_eq!(paths, [LIST, &ban, &kick, &unban]);
    mock.shutdown().await;
}

type Sent<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + 'a>>;
type OtherCall = (&'static str, fn(&ActionExecutor) -> Sent<'_>);

/// Every other way in which the bot talks to Discord.
const OTHER_CALLS: [OtherCall; 7] = [
    ("the answer to a button", |rest| {
        let kind = InteractionResponseType::DeferredChannelMessageWithSource;
        let later = InteractionResponse { kind, data: None };
        Box::pin(async move {
            rest.answer_interaction(1, "token", &later, two_bot_discord::LanePolicy::FailFast)
                .await
                .is_ok()
        })
    }),
    ("a checked read", |rest| {
        Box::pin(async {
            matches!(
                rest.get_json_strict("/channels/4444", two_bot_discord::LanePolicy::FailFast)
                    .await,
                Ok(Some(_))
            )
        })
    }),
    ("a single read", |rest| {
        Box::pin(async { matches!(rest.get_json_once("/channels/4444").await, Ok(Some(_))) })
    }),
    ("a repeated read", |rest| {
        Box::pin(async { matches!(rest.get_json("/channels/4444").await, Ok(Some(_))) })
    }),
    ("a role read", |rest| {
        Box::pin(async {
            let (channel, message) = ("44444444444444444", "66666666666666666");
            rest.fetch_self_role_message(channel, message).await.is_ok()
        })
    }),
    ("a role", |rest| {
        let mine = || async { Ok(true) };
        Box::pin(async move {
            let [guild, member, role] = ROLE;
            let step = rest.self_role_step(guild, member, role, true, mine).await;
            step.is_ok_and(|step| step.result.is_ok())
        })
    }),
    ("a kick", |rest| {
        Box::pin(async {
            let kick = rest.kick_paced("2222", "500", "synthetic").await;
            kick.outcome == KickOutcome::Kicked
        })
    }),
];

/// Discord takes two seconds to answer a lookup. No other call is lost, and none is sent
/// before that answer or twice.
#[tokio::test]
async fn a_lookup_costs_no_other_call_its_answer() {
    let mut failed = Vec::new();
    for (what, call) in OTHER_CALLS {
        let mock = slow_about_servers(Duration::from_secs(2)).await;
        let (membership, rest, _) = two_clients(&mock);
        let other = async {
            wait_for(&mock, LIST).await;
            call(&rest).await
        };
        let (listed, sent) = tokio::join!(membership.servers(), other);
        assert!(listed.is_ok());
        let requests = mock.requests();
        if !sent || requests.len() != 2 {
            failed.push(format!("{what}: {} sent", requests.len() - 1));
        }
        mock.shutdown().await;
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The lane of these tests does not let a reply take it from a lookup. The reply then goes
/// right after the lookup, before the calls that came later.
#[tokio::test]
async fn a_reply_keeps_its_place_among_the_calls_that_wait_for_a_lookup() {
    let mock = slow_about_servers(Duration::from_secs(1)).await;
    let (membership, rest, _) = two_clients(&mock);
    let [(_, answer_button), ..] = OTHER_CALLS;
    let calls = async {
        wait_for(&mock, LIST).await;
        tokio::join!(
            answer_button(&rest),
            rest.fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast),
            rest.fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast),
        )
    };
    let (_, (answered, first, second)) = tokio::join!(membership.servers(), calls);
    assert_eq!(
        (answered, first.is_ok(), second.is_ok()),
        (true, true, true)
    );
    let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
    let (button, channel) = (
        "/api/v10/interactions/1/token/callback",
        "/api/v10/channels/4444",
    );
    assert_eq!(paths, [LIST, button, channel, channel]);
    mock.shutdown().await;
}

/// Discord takes the answer to a button for three seconds, and a checked read has five. A
/// lookup that takes longer costs them that call, and it is not sent later.
#[tokio::test]
async fn a_call_waits_for_a_lookup_only_until_its_own_deadline() {
    let ([button, read, ..], mut failed) = (OTHER_CALLS, Vec::new());
    for ((what, call), lookup, sent, limit) in [
        (button, 2_200, true, 3_000),
        (button, 4_500, false, 3_000),
        (button, 60_000, false, 3_000),
        (read, 4_500, true, 5_500),
        (read, 60_000, false, 5_500),
    ] {
        let mock = slow_about_servers(Duration::from_millis(lookup)).await;
        let (membership, rest, _) = two_clients(&mock);
        let other = async {
            wait_for(&mock, LIST).await;
            let began = Instant::now();
            (call(&rest).await, began.elapsed())
        };
        let (_, (answered, took)) = tokio::join!(membership.servers(), other);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let calls = mock.requests().len() - 1;
        let in_time = took < Duration::from_millis(limit);
        if (answered, calls, in_time) != (sent, usize::from(sent), true) {
            failed.push(format!(
                "{what}, {lookup} ms: {answered}, {calls} sent, {took:?}"
            ));
        }
        mock.shutdown().await;
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Ownership of a role change is checked right before it is sent. A lookup that starts at
/// that moment does not come between the two.
#[tokio::test]
async fn a_lookup_does_not_come_between_a_role_and_its_last_check() {
    let mock = slow_about_servers(Duration::from_secs(1)).await;
    let (membership, rest, _) = two_clients(&mock);
    let mine = || async { Ok(true) };
    let lookup = std::cell::RefCell::new(None);
    let journal = || async {
        *lookup.borrow_mut() = Some(tokio::spawn(async move { membership.servers().await }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(())
    };
    let [guild, member, role] = ROLE;
    let step = rest.self_role_step_journaled(guild, member, role, true, mine, journal);
    let step = step.await.unwrap();
    assert_eq!(step.result, Ok(()), "the role is given");
    let lookup = lookup.take().unwrap().await.unwrap();
    assert!(lookup.is_ok(), "and the lookup comes after it");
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
