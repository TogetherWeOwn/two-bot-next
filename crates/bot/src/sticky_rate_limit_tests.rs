//! Discord answers the repost of a sticky with 429, and nobody writes after that (#3658). The
//! bot, its database and its send lane are the real ones. Only Discord is a loopback double.

use super::sticky_lane_tests::{bot, database, due_again, put_sticky};
use super::{gates, message, router_with_commands, wait_for_timeout};
use super::{ActivityOutcome, CommandRuntime, CHANNEL, GUILD};
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twilight_model::{channel::Message, gateway::event::Event, id::Id};
use two_bot_core::sticky::store;
use two_bot_discord::ratelimit_guard::{GuardConfig, RateLimitGuard};
use two_bot_discord::ActionExecutor;
use two_bot_testsupport::TestDatabase;

const FIRST: u64 = 9_000_000_000_000_000_000;
/// Longer than the bot pauses between two tries, and than one try waits for the send lane.
const SETTLED: Duration = Duration::from_secs(8);

#[derive(Default)]
struct State {
    last_id: u64,
    /// Each channel in Discord's order: the message and its text.
    channels: HashMap<u64, Vec<(u64, String)>>,
    /// Answers to the next posts. Without one, Discord posts the message.
    answers: VecDeque<ScriptedResponse>,
    /// The same for deletes, and for reads of the channel.
    delete_answers: VecDeque<ScriptedResponse>,
    read_answers: VecDeque<ScriptedResponse>,
    /// When a post reached Discord, and its nonce.
    posts: Vec<(Instant, u64)>,
}

impl State {
    fn add(&mut self, channel: u64, text: &str) -> u64 {
        self.last_id += 1;
        let messages = self.channels.entry(channel).or_default();
        messages.push((self.last_id, text.to_owned()));
        self.last_id
    }

    fn answer(&mut self, request: &RestRequest) -> ScriptedResponse {
        if request.path.ends_with("/callback") {
            return ScriptedResponse::status(204);
        }
        if request.path.contains("/webhooks/") {
            return ScriptedResponse::json(200, json!({"id": "99"}));
        }
        let Some((_, path)) = request.path.split_once("/channels/") else {
            // An answer to a command.
            return ScriptedResponse::json(200, json!({"id": "99"}));
        };
        let channel = path.split('/').next().unwrap().parse().unwrap();
        if request.method == "DELETE" {
            if let Some(answer) = self.delete_answers.pop_front() {
                return answer;
            }
            let id: u64 = request.path.rsplit('/').next().unwrap().parse().unwrap();
            let messages = self.channels.entry(channel).or_default();
            messages.retain(|message| message.0 != id);
            return ScriptedResponse::status(204);
        }
        if request.method == "GET" {
            if let Some(answer) = self.read_answers.pop_front() {
                return answer;
            }
            let after = request.path.split("after=").nth(1).unwrap();
            let after: u64 = after.split('&').next().unwrap().parse().unwrap();
            let messages = self.channels.entry(channel).or_default();
            let below = messages.iter().filter(|message| message.0 > after);
            // Discord leaves `bot` out for members, and gives the newest message first.
            let messages: Vec<Value> = below
                .rev()
                .map(|(id, text)| match text.as_str() {
                    "chat" => json!({"id": id.to_string(), "author": {}}),
                    _ => json!({"id": id.to_string(), "author": {"bot": true}}),
                })
                .collect();
            return ScriptedResponse::json(200, json!(messages));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        self.posts
            .push((Instant::now(), body["nonce"].as_u64().unwrap()));
        if let Some(answer) = self.answers.pop_front() {
            return answer;
        }
        let id = self.add(channel, body["content"].as_str().unwrap());
        ScriptedResponse::json(200, json!({"id": id.to_string()}))
    }
}

pub(super) struct World {
    db: TestDatabase,
    pub(super) rest: MockRest,
    pub(super) bot: Arc<CommandRuntime>,
    state: Arc<Mutex<State>>,
}

impl World {
    pub(super) async fn new(answers: impl IntoIterator<Item = ScriptedResponse>) -> Self {
        Self::with_bot(answers, bot).await
    }

    async fn with_bot(
        answers: impl IntoIterator<Item = ScriptedResponse>,
        start: fn(&PgPool, &MockRest) -> Arc<CommandRuntime>,
    ) -> Self {
        let db = database().await;
        sqlx::query("UPDATE sticky_messages SET last_message_id = $1")
            .bind(FIRST.to_string())
            .execute(db.pool())
            .await
            .unwrap();
        let state = Arc::new(Mutex::new(State {
            last_id: FIRST,
            channels: HashMap::from([(CHANNEL, vec![(FIRST, "rules".to_owned())])]),
            answers: answers.into_iter().collect(),
            ..State::default()
        }));
        let shared = Arc::clone(&state);
        let rest = MockRest::with_responder(move |request| {
            let answer = shared.lock().unwrap().answer(request);
            let slow = if request.method == "POST" { 100 } else { 20 };
            answer.delayed(Duration::from_millis(slow))
        })
        .await;
        let bot = start(db.pool(), &rest);
        Self {
            db,
            rest,
            bot,
            state,
        }
    }

    pub(super) async fn with_deletes(answers: impl IntoIterator<Item = ScriptedResponse>) -> Self {
        let world = Self::new([]).await;
        world.state.lock().unwrap().delete_answers = answers.into_iter().collect();
        world
    }

    pub(super) fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// Another channel has the same sticky.
    pub(super) async fn add_sticky(&self, channel: u64) {
        let id = self.state.lock().unwrap().add(channel, "rules");
        sqlx::query(
            "INSERT INTO sticky_messages
             SELECT (jsonb_populate_record(s, jsonb_build_object(
                      'channel_id', $1::text, 'last_message_id', $2::text))).*
               FROM sticky_messages s",
        )
        .bind(channel.to_string())
        .bind(id.to_string())
        .execute(self.pool())
        .await
        .unwrap();
    }

    pub(super) async fn say(&self) -> ActivityOutcome {
        self.bot.on_message(&self.write(CHANNEL)).await
    }

    /// A member writes in `channel`, and the bot does not hear it.
    pub(super) fn write(&self, channel: u64) -> Message {
        let mut chat = message(1, channel, false, Some(GUILD));
        chat.id = Id::new(self.state.lock().unwrap().add(channel, "chat"));
        chat
    }

    pub(super) async fn other_bot_says(&self, text: &str) {
        let id = self.state.lock().unwrap().add(CHANNEL, text);
        let mut chat = message(1, CHANNEL, true, Some(GUILD));
        chat.id = Id::new(id);
        assert_eq!(self.bot.on_message(&chat).await, ActivityOutcome::None);
    }

    /// Another process of the bot starts with the same database.
    pub(super) async fn restart(&mut self) {
        self.replace_bot();
        self.bot.dispatch_remaining(&Event::Resumed);
    }

    /// Discord has not confirmed the connection of the new process yet.
    pub(super) fn replace_bot(&mut self) {
        drop(self.bot.dispatch_guard());
        self.bot = bot(self.pool(), &self.rest);
    }

    pub(super) fn answer_reads(&self, answers: impl IntoIterator<Item = ScriptedResponse>) {
        self.state.lock().unwrap().read_answers = answers.into_iter().collect();
    }

    pub(super) fn reads(&self) -> usize {
        self.reads_of(CHANNEL)
    }

    pub(super) fn reads_of(&self, channel: u64) -> usize {
        let path = format!("/channels/{channel}/messages?");
        let requests = self.rest.requests();
        let reads = requests.iter().filter(|request| request.method == "GET");
        reads.filter(|read| read.path.contains(&path)).count()
    }

    /// The bot's repost of a sticky whose cooldown is over gets the first answer.
    pub(super) async fn say_when_due(&self) {
        due_again(self.pool()).await;
        assert_eq!(self.say().await, ActivityOutcome::Held);
        assert_eq!(self.posts().len(), 1);
    }

    pub(super) fn texts(&self) -> Vec<String> {
        self.texts_in(CHANNEL)
    }

    pub(super) fn texts_in(&self, channel: u64) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let sent = state.channels.get(&channel).into_iter().flatten();
        sent.map(|sent| sent.1.clone()).collect()
    }

    pub(super) fn posts(&self) -> Vec<Instant> {
        let state = self.state.lock().unwrap();
        state.posts.iter().map(|post| post.0).collect()
    }

    pub(super) async fn wait_for(&self, texts: &[&str]) {
        self.wait_for_up_to(texts, 2 * SETTLED).await;
    }

    pub(super) async fn wait_for_up_to(&self, texts: &[&str], time: Duration) {
        let done = || self.texts() == texts;
        wait_for_timeout(done, "the sticky below the last message", time).await;
    }

    pub(super) async fn audit(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT outcome FROM automation_audit_log WHERE action = 'sticky.run'
              ORDER BY created_at",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// Nothing more happens, and each post had its own nonce.
    pub(super) async fn end(self, texts: &[&str], posts: usize) {
        tokio::time::sleep(SETTLED).await;
        assert_eq!(self.texts(), texts);
        let mut nonces: Vec<u64> = {
            let state = self.state.lock().unwrap();
            state.posts.iter().map(|post| post.1).collect()
        };
        assert_eq!(nonces.len(), posts);
        nonces.dedup();
        assert_eq!(nonces.len(), posts, "a nonce was used twice");
        drop(self.bot.dispatch_guard());
        self.rest.shutdown().await;
        self.db
            .close()
            .await
            .expect("drop only the owned test database");
    }
}

pub(super) fn rate_limited(seconds: f64) -> ScriptedResponse {
    ScriptedResponse::rate_limited(seconds, &seconds.to_string())
}

/// A limit for the whole bot pauses every bot of this process, also those of other tests. This
/// one shares nothing with them. It has no send lane.
fn bot_of_its_own(pool: &PgPool, rest: &MockRest) -> Arc<CommandRuntime> {
    let guard = Arc::new(RateLimitGuard::new(GuardConfig::default()).unwrap());
    let origin = Some(rest.origin());
    let executor = ActionExecutor::with_proxy_and_guard("test-token".into(), origin, guard);
    let router = router_with_commands(gates(true, false));
    CommandRuntime::new(pool.clone(), executor.unwrap(), router, GUILD, true)
}

/// Discord's documented 429 for the whole bot.
fn rate_limited_everywhere(seconds: f64) -> ScriptedResponse {
    let message = "You are being rate limited.";
    let body = json!({"message": message, "retry_after": seconds, "global": true});
    ScriptedResponse::json(429, body)
}

#[tokio::test]
async fn a_due_repost_is_made_once_discord_allows_it() {
    type StartBot = fn(&PgPool, &MockRest) -> Arc<CommandRuntime>;
    let limits: [(_, _, StartBot); 3] = [
        (rate_limited(1.0), 1, bot),
        (rate_limited(7.0), 7, bot),
        (rate_limited_everywhere(7.0), 7, bot_of_its_own),
    ];
    let worlds = limits.map(|(limit, seconds, start)| async move {
        let world = World::with_bot([limit], start).await;
        world.say_when_due().await;
        world.wait_for(&["chat", "rules"]).await;
        let posts = world.posts();
        let wait = posts[1] - posts[0];
        assert!(wait >= Duration::from_secs(seconds), "{wait:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(world.audit().await, ["post_failed", "ok"]);
        world.end(&["chat", "rules"], 2).await;
    });
    futures_util::future::join_all(worlds).await;
}

#[tokio::test]
async fn a_repost_at_the_end_of_the_cooldown_is_made_once_discord_allows_it() {
    let world = World::new([rate_limited(1.0)]).await;
    sqlx::query(
        "UPDATE sticky_messages SET debounce_seconds = 1, last_posted_at = clock_timestamp()",
    )
    .execute(world.pool())
    .await
    .unwrap();
    assert_eq!(world.say().await, ActivityOutcome::Held);
    world.wait_for(&["chat", "rules"]).await;
    world.end(&["chat", "rules"], 2).await;
}

#[tokio::test]
async fn messages_during_the_limit_share_one_repost() {
    let world = World::new([rate_limited(3.0)]).await;
    world.say_when_due().await;
    let outcomes = tokio::join!(world.say(), world.say(), world.say());
    let held = ActivityOutcome::Held;
    assert_eq!(outcomes, (held, held, held));
    world
        .wait_for(&["chat", "chat", "chat", "chat", "rules"])
        .await;
    world
        .end(&["chat", "chat", "chat", "chat", "rules"], 2)
        .await;
}

#[tokio::test]
async fn a_bot_that_is_limited_again_and_again_asks_slowly_and_logs_it_once() {
    let world = World::new([1.0, 0.1, 0.0].map(rate_limited)).await;
    world.say_when_due().await;
    let done = || world.posts().len() == 4;
    wait_for_timeout(done, "three more posts", 3 * SETTLED).await;
    for pair in world.posts().windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_secs(5));
    }
    world.wait_for(&["chat", "rules"]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(world.audit().await, ["post_failed", "ok"]);
    world.end(&["chat", "rules"], 4).await;
}

#[tokio::test]
async fn a_change_during_the_limit_ends_or_replaces_the_wait() {
    let removed = async {
        let world = World::new([rate_limited(1.0)]).await;
        world.say_when_due().await;
        store::delete_sticky(world.pool(), super::GUILD_S, super::CHANNEL_S)
            .await
            .unwrap();
        world.end(&["rules", "chat"], 1).await;
    };
    let replaced = async {
        let world = World::new([rate_limited(1.0)]).await;
        world.say_when_due().await;
        put_sticky(world.pool(), "new rules").await;
        world.end(&["chat", "new rules"], 2).await;
    };
    let stopped = async {
        let world = World::new([rate_limited(1.0)]).await;
        world.say_when_due().await;
        drop(world.bot.dispatch_guard());
        world.end(&["rules", "chat"], 1).await;
    };
    tokio::join!(removed, replaced, stopped);
}

/// Meanwhile an attempt ends that had lost the sticky before. Nobody knows whether it posted.
#[tokio::test]
async fn a_limit_never_ends_the_lock_of_an_unknown_post() {
    let locked = async || {
        let world = World::new([rate_limited(1.0)]).await;
        let unknown = async {
            let posted = || world.posts().len() == 1;
            wait_for_timeout(posted, "the post", SETTLED).await;
            store::mark_sticky_delivery_uncertain(
                world.pool(),
                super::GUILD_S,
                super::CHANNEL_S,
                "older",
            )
            .await
            .unwrap();
        };
        tokio::join!(world.say_when_due(), unknown);
        world
    };
    let nobody_looks = async {
        locked().await.end(&["rules", "chat"], 1).await;
    };
    let after_a_look = async {
        let world = locked().await;
        put_sticky(world.pool(), "new rules").await;
        world.end(&["chat", "new rules"], 2).await;
    };
    tokio::join!(nobody_looks, after_a_look);
}

#[tokio::test]
async fn a_refusal_or_an_unclear_answer_is_not_tried_again() {
    let answers = [(403, false), (400, false), (404, false), (500, true)];
    let worlds = answers.map(|(status, unclear)| async move {
        let world = World::new([ScriptedResponse::status(status)]).await;
        world.say_when_due().await;
        let sticky: (bool, bool) = sqlx::query_as(
            "SELECT delivery_uncertain, claim_token IS NOT NULL FROM sticky_messages",
        )
        .fetch_one(world.pool())
        .await
        .unwrap();
        assert_eq!(sticky, (unclear, unclear), "{status}");
        world.end(&["rules", "chat"], 1).await;
    });
    futures_util::future::join_all(worlds).await;
}

#[tokio::test]
async fn a_refusal_after_a_429_waits_for_new_chat() {
    let worlds = [400, 403, 404].map(|status| async move {
        let world = World::new([rate_limited(1.0), ScriptedResponse::status(status)]).await;
        world.say_when_due().await;
        tokio::time::sleep(Duration::from_millis(1600)).await;
        assert_eq!(world.say().await, ActivityOutcome::Held);
        assert_eq!(world.posts().len(), 2);
        tokio::time::sleep(SETTLED).await;
        assert_eq!(world.posts().len(), 2, "retried after {status}");
        assert_eq!(world.say().await, ActivityOutcome::Reposted);
        world.end(&["chat", "chat", "chat", "rules"], 3).await;
    });
    futures_util::future::join_all(worlds).await;
}

#[tokio::test]
async fn a_second_429_on_new_chat_starts_a_fresh_five_second_wait() {
    let world = World::new([rate_limited(1.0), rate_limited(1.0)]).await;
    world.say_when_due().await;
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(world.say().await, ActivityOutcome::Held);
    assert_eq!(world.posts().len(), 2);
    world.wait_for(&["chat", "chat", "rules"]).await;
    let posts = world.posts();
    let pause = posts[2] - posts[1];
    assert!(pause >= Duration::from_secs(5), "retried after {pause:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(world.audit().await, ["post_failed", "ok"]);
    world.end(&["chat", "chat", "rules"], 3).await;
}

#[tokio::test]
async fn a_sticky_recreated_after_a_429_waits_for_its_own_chat() {
    use super::{option, slash, CommandOptionValue};

    let world = World::new([rate_limited(1.0)]).await;
    world.say_when_due().await;
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let remove = slash("sticky-remove", Some(CHANNEL), vec![]);
    world.bot.on_interaction(&remove).await;
    assert_eq!(world.texts(), ["chat"]);
    let body = option("body", CommandOptionValue::String("new rules".into()));
    let mut create = slash("sticky", Some(CHANNEL), vec![body]);
    create.id = Id::new(8);
    world.bot.on_interaction(&create).await;
    tokio::time::sleep(SETTLED).await;
    assert_eq!(world.texts(), ["chat"]);
    assert_eq!(world.say().await, ActivityOutcome::Reposted);
    world.end(&["chat", "chat", "new rules"], 2).await;
}
