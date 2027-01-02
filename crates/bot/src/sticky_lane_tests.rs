//! Another call of this bot has the send lane when a sticky is due (#3599). The bot,
//! its database and its transport are the real ones. Only Discord is a loopback double.

use super::{
    gates, message, router_with_commands, wait_for_timeout, ActivityOutcome, CommandRuntime,
    CHANNEL, CHANNEL_S, GUILD, GUILD_S,
};
use crate::command_runtime::DISPATCH_LIMITS;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use crate::gateway_commands::GatewayCommandConfig;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twilight_model::gateway::{event::Event, payload::incoming::MessageCreate};
use twilight_model::{channel::Message, id::Id};
use two_bot_core::custom_commands::PutCommandInput;
use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, PgSendAdmission, SendAdmission,
    SendCompletion, SendCooldown, TokenKey,
};
use two_bot_core::sticky::{store, PutSticky};
use two_bot_discord::ActionExecutor;
use two_bot_testsupport::TestDatabase;

const TOKEN: &str = "sticky-lane-token";
const BUSY: Duration = Duration::from_millis(400);
/// Where members use text commands. The sticky is in [`CHANNEL`].
const COMMANDS: u64 = 4444;

/// The messages that are in a channel now: channel, id and text.
#[derive(Clone)]
struct Discord(Arc<Mutex<Vec<(u64, String, String)>>>);

impl Discord {
    fn new() -> Self {
        let old = (CHANNEL, "8000".to_owned(), "old copy".to_owned());
        Self(Arc::new(Mutex::new(vec![old])))
    }

    /// Discord takes 100 ms per call.
    async fn serve(&self) -> MockRest {
        let discord = self.clone();
        MockRest::with_responder(move |request| {
            discord.answer(request).delayed(Duration::from_millis(100))
        })
        .await
    }

    /// Like [`Self::serve`], but the first post in `channel` gets the answer `first`.
    async fn serve_first(&self, channel: u64, first: ScriptedResponse) -> MockRest {
        let (discord, first) = (self.clone(), Mutex::new(Some(first)));
        MockRest::with_responder(move |request| {
            if is_post_in(request, channel) {
                if let Some(answer) = first.lock().unwrap().take() {
                    return answer;
                }
            }
            discord.answer(request).delayed(Duration::from_millis(100))
        })
        .await
    }

    fn answer(&self, request: &RestRequest) -> ScriptedResponse {
        let mut messages = self.0.lock().unwrap();
        let path = request.path.strip_prefix("/api/v10/channels/").unwrap();
        let parts: Vec<&str> = path.split('/').collect();
        let channel = parts[0].parse().unwrap();
        match (request.method.as_str(), parts.get(2)) {
            ("POST", None) => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let id = body["nonce"].as_u64().unwrap() + 9_000_000;
                let text = body["content"].as_str().unwrap().to_owned();
                messages.push((channel, id.to_string(), text));
                ScriptedResponse::json(200, json!({"id": id.to_string()}))
            }
            ("DELETE", Some(id)) => {
                messages.retain(|message| message.1 != **id);
                ScriptedResponse::status(204)
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    fn texts_in(&self, channel: u64) -> Vec<String> {
        let messages = self.0.lock().unwrap();
        let here = messages.iter().filter(|message| message.0 == channel);
        here.map(|message| message.2.clone()).collect()
    }
}

fn is_post_in(request: &RestRequest, channel: u64) -> bool {
    let path = format!("/channels/{channel}/messages");
    request.method == "POST" && request.path.ends_with(&path)
}

fn posts_in(rest: &MockRest, channel: u64) -> usize {
    let requests = rest.requests();
    let posts = requests.iter().filter(|call| is_post_in(call, channel));
    posts.count()
}

fn sticky_posts(rest: &MockRest) -> usize {
    posts_in(rest, CHANNEL)
}

pub(super) async fn put_sticky(pool: &PgPool, body: &str) {
    let input = PutSticky {
        guild_id: GUILD_S,
        channel_id: CHANNEL_S,
        body,
        debounce_seconds: 5,
        enabled: true,
        actor_id: "77",
        now_ms: now_millis_for_test(),
    };
    store::put_sticky(pool, &input).await.unwrap();
}

/// A bot with a sticky that was last posted two minutes ago.
pub(super) async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("isolated migrated disposable DB");
    put_sticky(db.pool(), "rules").await;
    due_again(db.pool()).await;
    db
}

/// The next round starts with the copy that [`Discord::new`] has.
async fn old_copy_again(pool: &PgPool) {
    sqlx::query("UPDATE sticky_messages SET last_message_id = '8000'")
        .execute(pool)
        .await
        .unwrap();
    due_again(pool).await;
}

pub(super) async fn due_again(pool: &PgPool) {
    sqlx::query(
        "UPDATE sticky_messages SET last_message_id = COALESCE(last_message_id, '8000'),
                last_posted_at = clock_timestamp() - interval '2 minutes'",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn bot_with(pool: &PgPool, rest: &MockRest, lane: Arc<dyn SendAdmission>) -> Arc<CommandRuntime> {
    let executor =
        ActionExecutor::with_admission(TOKEN.to_owned(), Some(rest.origin()), lane).unwrap();
    let router = router_with_commands(gates(true, false));
    CommandRuntime::new(pool.clone(), executor, router, GUILD, true)
}

pub(super) fn lane(pool: &PgPool) -> PgSendAdmission {
    PgSendAdmission::new(pool.clone(), TOKEN).unwrap()
}

pub(super) fn bot(pool: &PgPool, rest: &MockRest) -> Arc<CommandRuntime> {
    bot_with(pool, rest, Arc::new(lane(pool)))
}

/// Another Discord call of the bot that has the lane for `time`.
async fn hold_lane(pool: &PgPool, time: Duration) -> tokio::task::JoinHandle<Instant> {
    let permit = lane(pool).admit().await.expect("the lane is free");
    tokio::spawn(async move {
        tokio::time::sleep(time).await;
        permit
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .expect("the lane is given back");
        Instant::now()
    })
}

async fn say(bot: &CommandRuntime, id: u64) -> ActivityOutcome {
    bot.on_message(&chat(id)).await
}

async fn sticky(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(s) FROM sticky_messages s")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Nothing keeps the next message from moving the sticky, except the cooldown.
fn assert_released(sticky: &Value) {
    assert_eq!(sticky["delivery_uncertain"], false, "{sticky}");
    assert_eq!(sticky["claim_token"], Value::Null, "{sticky}");
}

async fn sticky_audits(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT outcome, reason FROM automation_audit_log WHERE action = 'sticky.run'
          ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_sticky_waits_for_a_busy_lane_and_moves_once_per_cooldown() {
    let db = database().await;
    let (pool, discord) = (db.pool(), Discord::new());
    let rest = discord.serve().await;
    let bot = bot(pool, &rest);

    let other_call = hold_lane(pool, BUSY).await;
    let during_the_wait = async {
        tokio::time::sleep(BUSY / 2).await;
        say(&bot, 2).await
    };
    let (first, second) = tokio::join!(say(&bot, 1), during_the_wait);
    other_call.await.unwrap();
    assert_eq!(first, ActivityOutcome::Reposted);
    assert_eq!(second, ActivityOutcome::Held);
    assert_eq!(discord.texts_in(CHANNEL), ["rules"]);
    assert_eq!(sticky_posts(&rest), 1);
    assert_released(&sticky(pool).await);
    assert_eq!(sticky_audits(pool).await, [("ok".to_owned(), None)]);

    // The five seconds start at the post, not at the message that waited for it.
    let since_post: f64 = sqlx::query_scalar(
        "SELECT extract(epoch from clock_timestamp() - last_posted_at)::float8
           FROM sticky_messages",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(since_post < BUSY.as_secs_f64(), "{since_post}");
    assert_eq!(say(&bot, 3).await, ActivityOutcome::Held);
    sqlx::query("UPDATE sticky_messages SET last_posted_at = last_posted_at - interval '5 s'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(say(&bot, 4).await, ActivityOutcome::Reposted);
    assert_eq!(discord.texts_in(CHANNEL), ["rules"]);
    assert_eq!(sticky_posts(&rest), 2);
    rest.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

async fn save_faq(pool: &PgPool) {
    let command = PutCommandInput {
        name: "faq".to_owned(),
        description: "FAQ".to_owned(),
        template: "answer".to_owned(),
        text_trigger: Some("!faq".to_owned()),
    };
    let now = two_bot_core::now_iso();
    two_bot_core::custom_command_service::put(pool, true, GUILD_S, "77", &command, "seed", &now)
        .await
        .unwrap();
}

/// A bot that answers `!faq`.
fn faq_bot(pool: &PgPool, rest: &MockRest) -> Arc<CommandRuntime> {
    let on = |name: &str| (name.to_owned(), "1".to_owned());
    let mut vars = HashMap::from([on("TWO_AUTOMATIONS"), on("TWO_TEXT_COMMANDS")]);
    vars.insert("TWO_AUTOMOD".to_owned(), "0".to_owned());
    let config = GatewayCommandConfig::from_map_for_activation(GUILD, &vars, false).unwrap();
    let bot = bot(pool, rest);
    bot.initialize_custom_commands_for_test(config);
    bot
}

/// Hands the bot a message as the gateway does. False if the bot dropped it.
fn receive(bot: &Arc<CommandRuntime>, message: Message) -> bool {
    let create = MessageCreate {
        channel_type: None,
        message,
    };
    bot.dispatch(&Event::MessageCreate(Box::new(create)))
}

fn chat(id: u64) -> Message {
    message(id, CHANNEL, false, Some(GUILD))
}

fn faq(member: u64, channel: u64) -> Message {
    let mut command = message(member, channel, false, Some(GUILD));
    command.author.id = Id::new(member);
    command.content = "!faq".to_owned();
    command
}

async fn wait_until_idle(bot: &CommandRuntime) {
    let idle = || (0..DISPATCH_LIMITS.len()).all(|lane| bot.lane_in_flight(lane) == 0);
    wait_for_timeout(idle, "all messages", Duration::from_secs(20)).await;
}

#[tokio::test]
async fn a_sticky_moves_while_text_commands_are_answered() {
    let db = database().await;
    let pool = db.pool();
    save_faq(pool).await;

    let mut members = 5000..;
    for commands in [3, 3, 3, 8] {
        let discord = Discord::new();
        let rest = discord.serve().await;
        let bot = faq_bot(pool, &rest);
        for member in members.by_ref().take(commands) {
            assert!(receive(&bot, faq(member, COMMANDS)));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(receive(&bot, chat(members.next().unwrap())));
        wait_until_idle(&bot).await;

        assert_eq!(discord.texts_in(COMMANDS), vec!["answer"; commands]);
        assert_eq!(
            discord.texts_in(CHANNEL),
            ["rules"],
            "after {commands} commands"
        );
        assert_eq!(sticky_posts(&rest), 1, "after {commands} commands");
        rest.shutdown().await;
        old_copy_again(pool).await;
    }
    db.close().await.expect("drop only the owned test database");
}

/// Each member who did not get exactly one answer with the record `ok`, or none with a
/// record that says so: the member, the sends and the record.
async fn unclear_answers(
    pool: &PgPool,
    rest: &MockRest,
    members: Range<u64>,
) -> Vec<(u64, usize, Option<String>)> {
    let records: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, concat_ws('/', outcome, reason) FROM automation_audit_log
          WHERE id LIKE 'custom:text:result:%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let records: HashMap<_, _> = records.into_iter().collect();
    let sends = sends(rest);
    members
        .map(|member| {
            let message = message(member, COMMANDS, false, None).id.get();
            let record = records.get(&format!("custom:text:result:{message}"));
            let sent = sends.get(&message).copied().unwrap_or(0);
            (member, sent, record.cloned())
        })
        .filter(|(_, sent, record)| {
            !matches!(
                (sent, record.as_deref()),
                (1, Some("ok")) | (0, Some("failed/not_sent"))
            )
        })
        .collect()
}

/// How often the bot sent each post, by its nonce.
fn sends(rest: &MockRest) -> HashMap<u64, usize> {
    let mut sends = HashMap::new();
    for post in rest.requests().iter().filter(|call| call.method == "POST") {
        let body: Value = serde_json::from_slice(&post.body).unwrap();
        *sends.entry(body["nonce"].as_u64().unwrap()).or_default() += 1;
    }
    sends
}

/// #3599 and #3600 at the same moment. The burst is in another channel, then in the
/// sticky's own.
#[tokio::test]
async fn a_sticky_moves_while_thirty_members_use_a_command_and_the_lane_is_busy() {
    let db = database().await;
    let pool = db.pool();
    save_faq(pool).await;
    for (members, channel) in [(6000..6030, COMMANDS), (7000..7030, CHANNEL)] {
        let discord = Discord::new();
        let rest = discord.serve().await;
        let bot = faq_bot(pool, &rest);

        let other_call = hold_lane(pool, BUSY).await;
        let burst = members.clone().map(|member| faq(member, channel));
        let dropped = burst.filter(|command| !receive(&bot, command.clone()));
        assert_eq!(dropped.count(), 0, "dropped commands");
        tokio::time::sleep(BUSY / 2).await;
        assert!(receive(&bot, chat(members.end)), "dropped the chat message");
        other_call.await.unwrap();
        wait_until_idle(&bot).await;

        let unclear = unclear_answers(pool, &rest, members).await;
        assert!(unclear.is_empty(), "{unclear:?}");
        assert!(sends(&rest).values().all(|sends| *sends == 1));
        let mut stickies = discord.texts_in(CHANNEL);
        stickies.retain(|text| text != "answer");
        assert_eq!(stickies, ["rules"], "one sticky, and not the old copy");
        assert_released(&sticky(pool).await);
        rest.shutdown().await;
        old_copy_again(pool).await;
    }
    db.close().await.expect("drop only the owned test database");
}

/// The first post in `channel` may or may not be in Discord, in the middle of a burst.
/// Returns the bot's answer to the next message in the sticky's channel, and the unclear
/// answers without their member.
async fn burst_with_an_unknown_outcome_in(
    channel: u64,
) -> (ActivityOutcome, Vec<(usize, Option<String>)>) {
    let db = database().await;
    let pool = db.pool();
    save_faq(pool).await;
    let discord = Discord::new();
    let rest = discord
        .serve_first(channel, ScriptedResponse::status(500))
        .await;
    let bot = faq_bot(pool, &rest);
    let members = 8000..8030;
    let other_call = hold_lane(pool, BUSY).await;
    for member in members.clone() {
        assert!(receive(&bot, faq(member, COMMANDS)));
    }
    assert!(receive(&bot, chat(members.end)));
    other_call.await.unwrap();
    wait_until_idle(&bot).await;

    assert_eq!(posts_in(&rest, channel), 1, "the unknown one");
    // An unknown outcome keeps the lane. Free it, so that only the bot's own records can
    // stop a second send.
    sqlx::query("DELETE FROM public.discord_send_admission")
        .execute(pool)
        .await
        .unwrap();
    for member in members.clone() {
        assert!(receive(&bot, faq(member, COMMANDS)), "Discord repeats it");
    }
    let next = say(&bot, members.end + 1).await;
    wait_until_idle(&bot).await;
    assert!(sends(&rest).values().all(|sends| *sends == 1));
    let unclear = unclear_answers(pool, &rest, members).await;
    rest.shutdown().await;
    db.close().await.expect("drop only the owned test database");
    let unclear = unclear.into_iter().map(|(_, sent, record)| (sent, record));
    (next, unclear.collect())
}

#[tokio::test]
async fn a_sticky_with_an_unknown_outcome_in_a_burst_is_never_sent_again() {
    let (next, unclear) = burst_with_an_unknown_outcome_in(CHANNEL).await;
    assert_eq!(next, ActivityOutcome::Held);
    assert!(unclear.is_empty(), "{unclear:?}");
}

#[tokio::test]
async fn an_answer_with_an_unknown_outcome_in_a_burst_is_never_sent_again() {
    let (next, unclear) = burst_with_an_unknown_outcome_in(COMMANDS).await;
    assert_eq!(next, ActivityOutcome::Reposted, "the sticky was not sent");
    assert_eq!(unclear, [(1, None)], "one send without a result");
}

#[tokio::test]
async fn a_sticky_gives_up_on_a_lane_that_stays_busy_and_the_next_message_moves_it() {
    let db = database().await;
    let (pool, discord) = (db.pool(), Discord::new());
    let rest = discord.serve().await;
    let bot = bot(pool, &rest);
    let before = sticky(pool).await;

    let other_call = lane(pool).admit().await.expect("the lane is free");
    let outcome = tokio::time::timeout(Duration::from_secs(5), say(&bot, 1))
        .await
        .expect("the wait has an end");
    assert_eq!(outcome, ActivityOutcome::Held);
    assert!(rest.requests().is_empty());
    assert_eq!(sticky(pool).await, before, "no claim, fence or cooldown");
    let refusal = format!("discord was unreachable: {}", AdmissionError::Blocked);
    assert_eq!(
        sticky_audits(pool).await,
        [("post_failed".to_owned(), Some(refusal))]
    );

    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    assert_eq!(say(&bot, 2).await, ActivityOutcome::Reposted);
    assert_eq!(discord.texts_in(CHANNEL), ["rules"]);
    assert_eq!(sticky_posts(&rest), 1);
    rest.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn a_sticky_that_left_the_bot_after_a_busy_lane_is_never_sent_again() {
    let db = database().await;
    let pool = db.pool();
    let answer = ScriptedResponse::json(200, json!({"id": "9000"}));
    let (held, reposted) = (ActivityOutcome::Held, ActivityOutcome::Reposted);
    for (case, response, next_message) in [
        ("server error", ScriptedResponse::status(500), held),
        ("broken connection", answer.clone().truncated_body(), held),
        ("timeout", answer.delayed(Duration::from_secs(6)), held),
        // Discord did not post it, so the next message may.
        (
            "rate limit",
            ScriptedResponse::rate_limited(0.1, "1"),
            reposted,
        ),
    ] {
        put_sticky(pool, "rules").await;
        due_again(pool).await;
        let rest = Discord::new().serve_first(CHANNEL, response).await;
        let bot = bot(pool, &rest);
        let other_call = hold_lane(pool, BUSY).await;
        assert_eq!(say(&bot, 1).await, held, "{case}");
        other_call.await.unwrap();
        assert_eq!(sticky_posts(&rest), 1, "{case}: sent again");

        // The lane is free for the next message, so only the fence can stop it.
        sqlx::query("DELETE FROM public.discord_send_admission")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(say(&bot, 2).await, next_message, "{case}");
        let posts = 1 + usize::from(next_message == reposted);
        assert_eq!(sticky_posts(&rest), posts, "{case}");
        rest.shutdown().await;
    }
    db.close().await.expect("drop only the owned test database");
}

/// A lane that another call takes for [`BUSY`] each time the bot has made as many calls
/// as `taken_after` says.
#[derive(Debug)]
struct TakenLane {
    key: TokenKey,
    calls: AtomicUsize,
    taken_after: &'static [usize],
    free_at: Mutex<HashMap<usize, Instant>>,
}

impl TakenLane {
    fn after(taken_after: &'static [usize]) -> Arc<Self> {
        Arc::new(Self {
            key: TokenKey::for_bot_token(TOKEN).unwrap(),
            calls: AtomicUsize::new(0),
            taken_after,
            free_at: Mutex::default(),
        })
    }
}

struct GivenBack;

impl SendCompletion for GivenBack {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for TakenLane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let calls = self.calls.load(Ordering::SeqCst);
        let now = Instant::now();
        let taken = self.taken_after.contains(&calls)
            && now < *(self.free_at.lock().unwrap().entry(calls)).or_insert(now + BUSY);
        Box::pin(async move {
            if taken {
                return Err(AdmissionError::Blocked);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AdmissionPermit::new(Box::new(GivenBack)))
        })
    }
}

#[tokio::test]
async fn the_replaced_sticky_goes_when_another_call_takes_the_lane_after_the_post() {
    let db = database().await;
    let (pool, discord) = (db.pool(), Discord::new());
    let rest = discord.serve().await;
    let bot = bot_with(pool, &rest, TakenLane::after(&[1]));

    assert_eq!(say(&bot, 1).await, ActivityOutcome::Reposted);
    assert_eq!(discord.texts_in(CHANNEL), ["rules"], "one sticky");
    assert_eq!(rest.requests().len(), 2, "one post and one delete");
    rest.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn a_sticky_changed_during_the_wait_is_not_blocked_by_the_old_text() {
    let db = database().await;
    let (pool, discord) = (db.pool(), Discord::new());
    let rest = discord.serve().await;
    let bot = bot_with(pool, &rest, TakenLane::after(&[0, 1]));

    let change = async {
        tokio::time::sleep(BUSY / 2).await;
        put_sticky(pool, "new rules").await;
    };
    let (outcome, ()) = tokio::join!(say(&bot, 1), change);
    assert_eq!(outcome, ActivityOutcome::Held);
    assert_eq!(discord.texts_in(CHANNEL), ["old copy"]);
    assert_released(&sticky(pool).await);

    assert_eq!(say(&bot, 2).await, ActivityOutcome::Reposted);
    assert_eq!(discord.texts_in(CHANNEL), ["new rules"]);
    rest.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}
