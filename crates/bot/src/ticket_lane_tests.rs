//! Another call of this bot has the send lane while a ticket opens (#3557). The
//! PostgreSQL admission and the transport are the real ones. Only Discord is a
//! loopback double.

use super::*;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseType};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionPermit, PgSendAdmission, SendAdmission,
};
use two_bot_testsupport::TestDatabase;

const TOKEN: &str = "ticket-lane-token";
const MEMBERS: [&str; 2] = ["500", "501"];
/// The bot gives a press 2.5 seconds, and a busy machine needs part of them.
const BUSY: Duration = Duration::from_secs(1);

/// What an opening asks Discord for, in this order.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Category,
    Channel,
    Notice,
}

/// The call that has the lane.
#[derive(Clone, Copy, Debug)]
enum Other {
    Press,
    Read,
}

impl Other {
    async fn send(self, rest: &ActionExecutor) {
        match self {
            Self::Press => confirm_press(rest, 900).await,
            Self::Read => {
                let event = rest.get_scheduled_event("100", "901").await;
                assert!(event.unwrap().is_some());
            }
        }
    }
}

fn is_other(request: &RestRequest) -> bool {
    request.path.contains("/interactions/900/") || request.path.contains("/scheduled-events/901")
}

fn is_step(request: &RestRequest, step: Step) -> bool {
    match step {
        Step::Category => request.path.ends_with("/channels/200"),
        Step::Channel => request.method == "POST" && request.path.ends_with("/guilds/100/channels"),
        Step::Notice => request.method == "POST" && request.path.ends_with("/messages"),
    }
}

struct Channel {
    document: Value,
    messages: Vec<String>,
    deleted: bool,
}

/// Every channel that Discord made, as `600`, `601` and so on. The first message
/// in channel `600` is `6000`.
#[derive(Clone, Default)]
struct Discord(Arc<TaskMutex<Vec<Channel>>>);

impl Discord {
    async fn serve(
        &self,
        delay: impl Fn(&RestRequest) -> Duration + Send + Sync + 'static,
    ) -> MockRest {
        self.serve_losing(None, delay).await
    }

    /// Discord does the work of `lost`, and its answer never arrives.
    async fn serve_losing(
        &self,
        lost: Option<Step>,
        delay: impl Fn(&RestRequest) -> Duration + Send + Sync + 'static,
    ) -> MockRest {
        let discord = self.clone();
        MockRest::with_responder(move |request| {
            let answer = discord.answer(request);
            if lost.is_some_and(|step| is_step(request, step)) {
                return ScriptedResponse::status(500);
            }
            answer.delayed(delay(request))
        })
        .await
    }

    fn answer(&self, request: &RestRequest) -> ScriptedResponse {
        let mut channels = self.0.lock().unwrap();
        let body = || serde_json::from_slice::<Value>(&request.body).unwrap();
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/channels/200") => {
                ScriptedResponse::json(200, json!({"id": "200", "guild_id": "100", "type": 4}))
            }
            ("POST", "/guilds/100/channels") => {
                let asked = body();
                let document = json!({
                    "id": (600 + channels.len()).to_string(), "guild_id": "100", "type": 0,
                    "parent_id": asked["parent_id"], "topic": asked["topic"],
                    "permission_overwrites": asked["permission_overwrites"],
                });
                channels.push(Channel {
                    document: document.clone(),
                    messages: Vec::new(),
                    deleted: false,
                });
                ScriptedResponse::json(201, document)
            }
            ("POST", path) if path.ends_with("/callback") => ScriptedResponse::status(204),
            ("PATCH", _) => ScriptedResponse::json(200, json!({"id": "902"})),
            ("GET", path) if path.contains("/scheduled-events/") => {
                ScriptedResponse::json(200, json!({"id": "901"}))
            }
            (method, path) => {
                let path = path.strip_prefix("/channels/").unwrap();
                let id = path.split('/').next().unwrap().parse::<usize>().unwrap();
                let channel = &mut channels[id - 600];
                match method {
                    _ if channel.deleted => ScriptedResponse::json(404, json!({"code": 10003})),
                    "GET" => ScriptedResponse::json(200, channel.document.clone()),
                    "POST" => {
                        channel
                            .messages
                            .push(body()["content"].as_str().unwrap().into());
                        let sent = 10 * id + channel.messages.len() - 1;
                        ScriptedResponse::json(200, json!({"id": sent.to_string()}))
                    }
                    "DELETE" => {
                        channel.deleted = true;
                        ScriptedResponse::json(200, channel.document.clone())
                    }
                    _ => ScriptedResponse::status(500),
                }
            }
        }
    }

    /// Each channel's messages, and whether the channel is still there.
    fn channels(&self) -> Vec<(Vec<String>, bool)> {
        let channels = self.0.lock().unwrap();
        let seen = channels.iter().map(|c| (c.messages.clone(), !c.deleted));
        seen.collect()
    }
}

fn notice(member: &str) -> String {
    format!(
        "<@{member}> {}",
        TranscriptNotice::NinetyDays.opening_text()
    )
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("SKIP ticket lane: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable test database"),
    )
}

fn lane(db: &TestDatabase) -> PgSendAdmission {
    PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap()
}

/// The bot's calls to Discord, and its tickets, which use the same ones.
fn bot(db: &TestDatabase, discord: &MockRest) -> (ActionExecutor, TicketRuntime) {
    let rest = ActionExecutor::with_admission(
        TOKEN.to_owned(),
        Some(discord.origin()),
        Arc::new(lane(db)),
    )
    .unwrap();
    let config = TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: COOLDOWN_SECONDS,
    };
    let tickets =
        TicketRuntime::new(db.pool().clone(), rest.clone(), config, HashMap::new()).unwrap();
    tickets.set_bot_id(400);
    (rest, tickets)
}

async fn confirm_press(rest: &ActionExecutor, id: u64) {
    let response = InteractionResponse {
        kind: InteractionResponseType::DeferredChannelMessageWithSource,
        data: None,
    };
    rest.answer_interaction_with_blocked_retry(id, "press", &response)
        .await
        .expect("Discord confirms the press");
}

async fn open(tickets: &TicketRuntime, member: &str) -> String {
    let press = serde_json::from_value(json!({
        "application_id": "400", "authorizing_integration_owners": {"0": "100"},
        "id": "800", "token": "ticket-test", "type": 3, "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "100", "channel": {"id": "700", "type": 0, "name": "panel", "permissions": "0"},
        "data": {"custom_id": TICKET_OPEN_ID, "component_type": 2},
        "member": {
            "roles": [], "permissions": "0", "deaf": false, "mute": false, "flags": 0,
            "user": {"id": member, "username": "synthetic", "discriminator": "0", "avatar": null}
        }
    }))
    .unwrap();
    match tickets.execute(&press, TicketAction::Open).await {
        Ok(reply) => reply,
        Err(error) => error.reply(),
    }
}

async fn sent(discord: &MockRest, wanted: impl Fn(&RestRequest) -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !discord.requests().iter().any(&wanted) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call reached Discord");
}

/// Stop the opening right before `step`, let `other` take the lane, and go on.
async fn interrupt<T>(
    db: &TestDatabase,
    discord: &MockRest,
    step: Step,
    other: impl Future<Output = T>,
) -> T {
    match step {
        Step::Category => {}
        Step::Channel => sent(discord, |request| is_step(request, Step::Category)).await,
        Step::Notice => sent(discord, |request| is_step(request, Step::Channel)).await,
    }
    let mut pause = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE tickets IN EXCLUSIVE MODE")
        .execute(&mut *pause)
        .await
        .unwrap();
    let taken = other.await;
    pause.commit().await.unwrap();
    taken
}

/// The answers before a step leave time to stop the opening there.
fn pace(request: &RestRequest) -> Duration {
    if is_other(request) {
        BUSY
    } else if is_step(request, Step::Category) || is_step(request, Step::Channel) {
        Duration::from_millis(300)
    } else {
        Duration::ZERO
    }
}

/// Every ticket as its member, channel, status and receipt.
async fn tickets_of(db: &TestDatabase) -> Vec<(String, Option<String>, String, Option<String>)> {
    sqlx::query_as("SELECT opener_id, COALESCE(channel_id, protected_channel_id), status, transcript_notice_receipt FROM tickets ORDER BY opener_id, created_at")
        .fetch_all(db.pool())
        .await
        .unwrap()
}

/// What is wrong unless both members have one channel, one notice and its receipt.
async fn problem(db: &TestDatabase, discord: &Discord, replies: [String; 2]) -> Option<String> {
    let rows = tickets_of(db).await;
    let channels = discord.channels();
    let complete = rows.len() == 2
        && channels.len() == 2
        && rows.iter().zip(MEMBERS).all(|(row, member)| {
            let (opener, Some(channel), status, Some(receipt)) = row else {
                return false;
            };
            let kept = &channels[channel.parse::<usize>().unwrap() - 600];
            opener == member
                && status == "open"
                && *receipt == format!("{channel}0")
                && *kept == (vec![notice(member)], true)
        })
        && replies
            .iter()
            .all(|reply| reply.starts_with("Your ticket is ready: "));
    (!complete).then(|| format!("{replies:?}, rows {rows:?}, channels {channels:?}"))
}

#[tokio::test]
async fn a_busy_lane_delays_an_opening_and_strands_nobody() {
    let mut problems = Vec::new();
    for step in [Step::Category, Step::Channel, Step::Notice] {
        for other in [Other::Press, Other::Read] {
            let Some(db) = database().await else { return };
            let discord = Discord::default();
            let mock = discord.serve(pace).await;
            let (rest, tickets) = bot(&db, &mock);
            let first = async {
                if step == Step::Category {
                    sent(&mock, is_other).await;
                }
                open(&tickets, MEMBERS[0]).await
            };
            let second = async {
                let calling = other.send(&rest);
                tokio::pin!(calling);
                interrupt(&db, &mock, step, async {
                    tokio::select! {
                        () = &mut calling => panic!("the other call ended too early"),
                        () = sent(&mock, is_other) => {}
                    }
                })
                .await;
                calling.await;
                open(&tickets, MEMBERS[1]).await
            };
            let replies = tokio::join!(first, second).into();
            if let Some(problem) = problem(&db, &discord, replies).await {
                problems.push(format!("{other:?} before {step:?}: {problem}"));
            }
            mock.shutdown().await;
            db.close().await.unwrap();
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// The whole way of both presses, with nothing forced.
#[tokio::test]
async fn members_who_press_close_together_both_get_their_ticket() {
    let mut problems = Vec::new();
    for (each_call, apart) in [(150, 0), (150, 250), (300, 250), (300, 700)] {
        let Some(db) = database().await else { return };
        let discord = Discord::default();
        let mock = discord
            .serve(move |_| Duration::from_millis(each_call))
            .await;
        let (rest, tickets) = bot(&db, &mock);
        let press = |member: usize| {
            let (rest, tickets) = (&rest, &tickets);
            async move {
                tokio::time::sleep(Duration::from_millis(apart) * member as u32).await;
                confirm_press(rest, 800 + member as u64).await;
                let reply = open(tickets, MEMBERS[member]).await;
                let shown = rest.edit_interaction_response_with_blocked_retry(400, "press", &reply);
                assert!(shown.await.is_ok());
                reply
            }
        };
        let replies = tokio::join!(press(0), press(1)).into();
        if let Some(problem) = problem(&db, &discord, replies).await {
            problems.push(format!("{each_call} ms, {apart} ms apart: {problem}"));
        }
        mock.shutdown().await;
        db.close().await.unwrap();
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

async fn hold(lane: &PgSendAdmission) -> AdmissionPermit {
    loop {
        if let Ok(permit) = lane.admit().await {
            return permit;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The wait ends. Nothing is sent afterwards, nothing is left, and the member can
/// press again at once, also with the ordinary cooldown.
#[tokio::test]
async fn an_opening_that_waited_too_long_ends_and_can_be_tried_again() {
    for step in [Step::Channel, Step::Notice] {
        let Some(db) = database().await else { return };
        let discord = Discord::default();
        let mock = discord.serve(pace).await;
        let (_, tickets) = bot(&db, &mock);
        let lane = lane(&db);
        let started = Instant::now();
        let opening = async {
            let reply = open(&tickets, MEMBERS[0]).await;
            assert!(reply.starts_with("Ticket action failed"), "{reply}");
        };
        let holder = async {
            let permit = interrupt(&db, &mock, step, hold(&lane)).await;
            if step == Step::Notice {
                while tickets_of(&db).await[0].2 != "cleanup_pending" {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                permit.complete(None).await.unwrap();
                None
            } else {
                Some(permit)
            }
        };
        let ((), permit) = tokio::join!(opening, holder);
        assert!(started.elapsed() >= Duration::from_secs(6), "{step:?}");
        let left = tickets_of(&db).await;
        if let Some(permit) = permit {
            assert_eq!(left, []);
            permit.complete(None).await.unwrap();
        } else {
            assert_eq!(left[0].2, "closed");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let late = |request: &RestRequest| is_step(request, step);
        assert!(!mock.requests().iter().any(late), "{step:?}: sent late");
        assert!(discord.channels().iter().all(|(_, there)| !there));

        let reply = open(&tickets, MEMBERS[0]).await;
        assert!(reply.starts_with("Your ticket is ready: "), "{reply}");
        let (messages, there) = discord.channels().pop().unwrap();
        assert_eq!((messages, there), (vec![notice(MEMBERS[0])], true));
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// The lane becomes free right after the wait, while an attempt that began in time still
/// waits for the database. The opening ends as if the lane had stayed taken.
#[tokio::test]
async fn an_opening_that_gets_the_lane_too_late_sends_nothing() {
    for step in [Step::Channel, Step::Notice] {
        let Some(db) = database().await else { return };
        let discord = Discord::default();
        let mock = discord.serve(pace).await;
        let (_, tickets) = bot(&db, &mock);
        let lane = lane(&db);
        let opening = async {
            let reply = open(&tickets, MEMBERS[0]).await;
            assert!(reply.starts_with("Ticket action failed"), "{reply}");
        };
        let holder = async {
            let permit = interrupt(&db, &mock, step, hold(&lane)).await;
            tokio::time::sleep(Duration::from_millis(3500)).await;
            let mut pause = pause_lane(&db).await;
            tokio::time::sleep(OPEN_LANE_WAIT - Duration::from_millis(2500)).await;
            sqlx::query("UPDATE public.discord_send_admission SET in_flight = FALSE")
                .execute(&mut *pause)
                .await
                .unwrap();
            pause.commit().await.unwrap();
            drop(permit);
        };
        tokio::join!(opening, holder);
        let late = |request: &RestRequest| is_step(request, step);
        assert!(!mock.requests().iter().any(late), "{step:?}: sent late");
        assert!(discord.channels().iter().all(|(_, there)| !there));
        let left = tickets_of(&db).await;
        assert!(left.iter().all(|row| row.2 == "closed"), "{left:?}");

        let reply = open(&tickets, MEMBERS[0]).await;
        assert!(reply.starts_with("Your ticket is ready: "), "{reply}");
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// Nobody can take the lane or give it back until this ends.
async fn pause_lane(db: &TestDatabase) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut pause = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE public.discord_send_admission IN EXCLUSIVE MODE")
        .execute(&mut *pause)
        .await
        .unwrap();
    pause
}

/// A read and a write take the lane in different ways.
#[tokio::test]
async fn a_call_that_gets_the_lane_too_late_gives_it_back_unused() {
    let Some(db) = database().await else { return };
    let discord = Discord::default();
    let mock = discord.serve(pace).await;
    let (rest, _) = bot(&db, &mock);
    let request = TicketChannelRequest {
        guild_id: "100",
        category_id: "200",
        staff_role_id: "300",
        bot_id: "400",
        opener_id: MEMBERS[0],
        username: "synthetic",
        reservation_id: "reservation",
    };
    for step in [Step::Category, Step::Channel] {
        let pause = pause_lane(&db).await;
        let end = Instant::now() + Duration::from_millis(500);
        let rest = rest.starting_by(end);
        let call = async {
            match step {
                Step::Category => rest.fetch_ticket_channel("200").await.map(drop),
                _ => rest.create_ticket_channel(&request).await.map(drop),
            }
        };
        let (result, ()) = tokio::join!(call, async {
            tokio::time::sleep_until(end + Duration::from_millis(50)).await;
            pause.commit().await.unwrap();
        });
        assert!(result.unwrap_err().is_admission_blocked(), "{step:?}");
        assert!(mock.requests().is_empty(), "{step:?}: sent late");
        let permit = lane(&db).admit().await.expect("the lane is free");
        permit.complete(None).await.unwrap();
    }
    mock.shutdown().await;
    db.close().await.unwrap();
}

/// A busy machine can end the pause between two attempts long after the whole wait.
#[tokio::test(start_paused = true)]
async fn no_attempt_begins_after_the_wait() {
    let attempts = std::cell::Cell::new(0);
    let waiting = once_send_lane_is_free(OPEN_LANE_WAIT, |_| {
        attempts.set(attempts.get() + 1);
        std::future::ready(if attempts.get() == 1 {
            let taken = AdmissionError::Blocked.to_string();
            Err(Failure::Rest(DiscordError::Unavailable(taken)))
        } else {
            Ok(())
        })
    });
    let (result, ()) = tokio::join!(waiting, tokio::time::advance(2 * OPEN_LANE_WAIT));
    assert!(result.unwrap_err().send_lane_is_taken());
    assert_eq!(attempts.get(), 1);
}

/// Discord did the work, and its answer is lost. Only a refusal by the lane proves
/// that nothing was sent, so this call is never repeated.
#[tokio::test]
async fn a_send_without_an_answer_is_not_repeated() {
    for step in [Step::Channel, Step::Notice] {
        let Some(db) = database().await else { return };
        let discord = Discord::default();
        let mock = discord.serve_losing(Some(step), pace).await;
        let (_, tickets) = bot(&db, &mock);
        let opening = open(&tickets, MEMBERS[0]);
        // The lane stays taken until the lease of the unanswered call ends.
        let lease = async {
            sent(&mock, |request| is_step(request, step)).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            sqlx::query("UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1")
                .bind(IN_FLIGHT_LEASE_MS)
                .execute(db.pool())
                .await
                .unwrap();
        };
        let (reply, ()) = tokio::join!(opening, lease);
        assert!(reply.starts_with("Ticket action failed"), "{reply}");
        let sends = mock.requests();
        let sends = sends.iter().filter(|request| is_step(request, step));
        assert_eq!(sends.count(), 1, "{step:?}: sent again");
        let (status, there) = match step {
            // Recovery finds the channel by its topic.
            Step::Channel => ("creating", true),
            _ => ("closed", false),
        };
        assert_eq!(tickets_of(&db).await[0].2, status);
        assert_eq!(discord.channels()[0].1, there);
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}
