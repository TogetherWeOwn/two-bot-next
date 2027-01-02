use super::{
    executor_at, gates, message, option, read_rest_request, router_with_commands, slash,
    ActivityOutcome, CommandOptionValue, CommandRuntime, Message, CHANNEL, CHANNEL_S, GUILD,
    GUILD_S,
};
use futures_util::FutureExt;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::RangeInclusive;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, PgSendAdmission, SendAdmission, TokenKey,
    IN_FLIGHT_LEASE_MS,
};
use two_bot_core::sticky::{store, PutSticky};
use two_bot_discord::ratelimit_guard::{GuardConfig, RateLimitGuard};
use two_bot_discord::repost::REFUSED_STICKY_WAIT_MS;
use two_bot_discord::{ActionExecutor, DiscordError};
use two_bot_testsupport::TestDatabase;

const OLD: &str = "8000000000000000001";
const FIRST_ID: u64 = 9_000_000_000_000_000_100;
const ORPHAN: &str = "9000000000000000100";
pub(super) const BODY: &str = "synthetic sticky body";

#[derive(Clone, Copy)]
pub(super) enum FirstPost {
    Confirm,
    LostResponse,
    Held,
    HeldThenRejected,
    HeldThenLost,
    HeldThenRateLimited,
    RateLimited,
    GlobalLimit,
    Rejected,
}

impl FirstPost {
    fn is_held(self) -> bool {
        matches!(
            self,
            Self::Held | Self::HeldThenRejected | Self::HeldThenLost | Self::HeldThenRateLimited
        )
    }

    fn is_in_the_channel(self) -> bool {
        matches!(
            self,
            Self::Confirm | Self::LostResponse | Self::Held | Self::HeldThenLost
        )
    }

    fn answer(self, id: &str) -> Option<(u16, String)> {
        let slow_down = |seconds: f64, global: bool| {
            let body = serde_json::json!({
                "message": "slow down", "retry_after": seconds, "global": global,
            });
            Some((429, body.to_string()))
        };
        match self {
            Self::Confirm | Self::Held => Some((200, serde_json::json!({ "id": id }).to_string())),
            Self::LostResponse | Self::HeldThenLost => None,
            Self::Rejected | Self::HeldThenRejected => Some((403, "{}".into())),
            Self::HeldThenRateLimited => slow_down(2.0, false),
            Self::RateLimited => slow_down(8.0, false),
            Self::GlobalLimit => slow_down(9.0, true),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Cleanup {
    Deleted,
    Forbidden,
}

#[derive(Default)]
struct DiscordState {
    issued: u64,
    posts: Vec<serde_json::Value>,
    posted_at: Vec<Instant>,
    live: BTreeMap<String, serde_json::Value>,
    more_channels: BTreeSet<String>,
    posted_in: BTreeMap<String, String>,
    latency: Duration,
}

impl DiscordState {
    fn next_id(&mut self) -> u64 {
        self.issued += 1;
        FIRST_ID - 1 + self.issued
    }

    fn is_channel(&self, path: &str) -> bool {
        path == messages_in(CHANNEL) || self.more_channels.contains(path)
    }
}

pub(super) struct Discord {
    origin: String,
    state: Arc<Mutex<DiscordState>>,
    accepted: Arc<Notify>,
    finish: Arc<Notify>,
    server: JoinHandle<()>,
}

impl Drop for Discord {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Double {
    state: Arc<Mutex<DiscordState>>,
    accepted: Arc<Notify>,
    finish: Arc<Notify>,
    script: Vec<FirstPost>,
    cleanup: Cleanup,
}

impl Double {
    async fn answer(
        &self,
        (method, path, body): (String, String, Vec<u8>),
    ) -> Option<(u16, String)> {
        let (above, last) = path.rsplit_once('/').expect("an absolute path");
        let deletes = method == "DELETE";
        let channel = if deletes { above } else { &path };
        let latency = {
            let state = self.state.lock().expect("state");
            if !state.is_channel(channel) {
                return Some((200, r#"{"id":"99"}"#.into()));
            }
            state.latency
        };
        if deletes {
            if matches!(self.cleanup, Cleanup::Forbidden) {
                return Some((403, "{}".into()));
            }
            self.state.lock().expect("state").live.remove(last);
            tokio::time::sleep(latency).await;
            return Some((204, String::new()));
        }
        let body: serde_json::Value = serde_json::from_slice(&body).expect("runtime sends JSON");
        let (scripted, id) = {
            let mut state = self.state.lock().expect("state");
            let scripted = self.script.get(state.posts.len()).copied();
            let id = state.next_id().to_string();
            state.posts.push(body.clone());
            state.posted_at.push(Instant::now());
            state.posted_in.insert(id.clone(), path.clone());
            if scripted.is_none_or(FirstPost::is_in_the_channel) {
                state.live.insert(id.clone(), body);
            }
            (scripted, id)
        };
        if scripted.is_some() {
            self.accepted.notify_one();
        }
        let reply = scripted.unwrap_or(FirstPost::Confirm);
        if reply.is_held() {
            self.finish.notified().await;
        }
        tokio::time::sleep(latency).await;
        reply.answer(&id)
    }
}

impl Discord {
    pub(super) async fn start(first: FirstPost, cleanup: Cleanup) -> Self {
        Self::scripted(vec![first], cleanup).await
    }

    async fn scripted(script: Vec<FirstPost>, cleanup: Cleanup) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback double");
        let address = listener.local_addr().expect("loopback address");
        let state = Arc::new(Mutex::new(DiscordState::default()));
        state
            .lock()
            .expect("state")
            .live
            .insert(OLD.into(), serde_json::json!({"id": OLD, "content": BODY}));
        let (accepted, finish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let double = Arc::new(Double {
            state: state.clone(),
            accepted: accepted.clone(),
            finish: finish.clone(),
            script,
            cleanup,
        });
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let double = double.clone();
                connections.spawn(async move {
                    let Some(request) = read_rest_request(&mut stream).await else {
                        return;
                    };
                    if let Some((status, body)) = double.answer(request).await {
                        let response = format!(
                            "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            origin: format!("http://{address}"),
            state,
            accepted,
            finish,
            server,
        }
    }

    fn runtime(&self, pool: PgPool) -> Arc<CommandRuntime> {
        let origin = Some(self.origin.clone());
        let hurried = ActionExecutor::with_proxy_and_moderation_timeout(
            "test-token".into(),
            origin,
            Duration::from_millis(500),
        );
        runtime_with(&pool, hurried.expect("loopback executor"))
    }

    pub(super) fn production_lane_runtime(&self, pool: &PgPool) -> Arc<CommandRuntime> {
        let lane = PgSendAdmission::new(pool.clone(), "test-token").expect("send lane");
        runtime_on(self, pool, Arc::new(lane))
    }

    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.accepted.notified())
            .await
            .expect("the post reaches Discord");
    }

    pub(super) fn next_id(&self) -> u64 {
        self.state.lock().expect("state").next_id()
    }

    pub(super) fn posts(&self) -> Vec<serde_json::Value> {
        self.state.lock().expect("state").posts.clone()
    }

    fn live_ids(&self) -> Vec<String> {
        let state = self.state.lock().expect("state");
        state.live.keys().cloned().collect()
    }

    pub(super) fn live(&self) -> Vec<(u64, String)> {
        let state = self.state.lock().expect("state");
        let live = state.live.iter().map(|(id, body)| {
            let text = body["content"].as_str().expect("content");
            (id.parse().expect("message id"), text.to_owned())
        });
        live.collect()
    }

    pub(super) fn set_latency(&self, latency: Duration) {
        self.state.lock().expect("state").latency = latency;
    }
}

fn runtime_with(pool: &PgPool, executor: ActionExecutor) -> Arc<CommandRuntime> {
    let router = router_with_commands(gates(true, true));
    CommandRuntime::new(pool.clone(), executor, router, GUILD, true)
}

pub(super) async fn fixture(
    run: impl for<'a> FnOnce(&'a TestDatabase) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
) {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("isolated migrated disposable DB");
    put_sticky(db.pool(), CHANNEL_S, 5).await;
    sqlx::query(
        "UPDATE sticky_messages SET last_message_id = $1,
                last_posted_at = clock_timestamp() - interval '2 minutes'",
    )
    .bind(OLD)
    .execute(db.pool())
    .await
    .expect("a sticky that is due");
    let result = AssertUnwindSafe(run(&db)).catch_unwind().await;
    db.close().await.expect("drop only the owned test database");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn put_sticky(pool: &PgPool, channel_id: &str, debounce_seconds: u64) {
    let input = PutSticky {
        guild_id: GUILD_S,
        channel_id,
        body: BODY,
        debounce_seconds,
        enabled: true,
        actor_id: "77",
        now_ms: now_millis_for_test(),
    };
    store::put_sticky(pool, &input).await.expect("sticky");
}

async fn row(pool: &PgPool) -> Option<serde_json::Value> {
    sqlx::query_scalar("SELECT to_jsonb(s) FROM sticky_messages s WHERE channel_id = $1")
        .bind(CHANNEL_S)
        .fetch_optional(pool)
        .await
        .expect("persisted sticky")
}

async fn activity(runtime: &Arc<CommandRuntime>, id: u64) -> ActivityOutcome {
    deliver(runtime, &message(id, CHANNEL, false, Some(GUILD))).await
}

async fn message_at(runtime: &Arc<CommandRuntime>, id: u64) -> ActivityOutcome {
    message_in(runtime, CHANNEL, id).await
}

async fn message_in(runtime: &Arc<CommandRuntime>, channel: u64, id: u64) -> ActivityOutcome {
    let mut exact = message(1, channel, false, Some(GUILD));
    exact.id = twilight_model::id::Id::new(id);
    deliver(runtime, &exact).await
}

async fn deliver(runtime: &Arc<CommandRuntime>, message: &Message) -> ActivityOutcome {
    tokio::time::timeout(Duration::from_secs(15), runtime.on_message(message))
        .await
        .expect("runtime sticky attempt terminates")
}

async fn assert_not_replaced(pool: &PgPool) {
    let sticky = row(pool).await.expect("sticky retained");
    assert_eq!(sticky["last_message_id"], OLD);
    assert_locked(pool).await;
}

async fn fail_first_record(pool: &PgPool) {
    refuse_to_save(pool, ORPHAN).await;
}

async fn refuse_to_save(pool: &PgPool, id: &str) {
    let sql = format!(
        "CREATE FUNCTION refuse_first_save() RETURNS trigger AS $$
         BEGIN RAISE EXCEPTION 'synthetic record refusal'; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER refuse_first_save BEFORE UPDATE ON sticky_messages FOR EACH ROW
         WHEN (NEW.last_message_id = '{id}') EXECUTE FUNCTION refuse_first_save();"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .expect("refuse to save this post");
}

#[tokio::test]
async fn sticky_ends_up_below_the_last_message() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
            assert_eq!(activity(&runtime, 2).await, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(
                discord.posts().len(),
                2,
                "shortest trace: [message, message within 5 s, silence]; message 2 stays below the sticky"
            );
        })
    })
    .await;
}

async fn one_second_cooldown(pool: &PgPool) {
    sqlx::query("UPDATE sticky_messages SET debounce_seconds = 1")
        .execute(pool)
        .await
        .expect("shorten the cooldown");
}

#[tokio::test]
async fn a_burst_in_the_cooldown_moves_the_sticky_once() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
            for id in 2..12 {
                assert_eq!(activity(&runtime, id).await, ActivityOutcome::Held);
            }
            assert_eq!(discord.posts().len(), 1, "nothing moves in the cooldown");
            tokio::time::sleep(Duration::from_secs(4)).await;
            assert_eq!(discord.posts().len(), 2, "one repost for the whole burst");
            assert_eq!(discord.live_ids(), ["9000000000000000101"]);
        })
    })
    .await;
}

fn sent_after(post: u64) -> u64 {
    9_000_000_000_000_000_100 + post
}

async fn message_during_the_first_repost(discord: &Discord, pool: &PgPool) -> Arc<CommandRuntime> {
    one_second_cooldown(pool).await;
    let runtime = unhurried_runtime(discord, pool);
    let first = {
        let runtime = runtime.clone();
        tokio::spawn(async move { message_at(&runtime, sent_after(0) - 1).await })
    };
    discord.entered().await;
    let during = message_at(&runtime, sent_after(0)).await;
    assert_eq!(during, ActivityOutcome::Held);
    discord.finish.notify_one();
    assert_eq!(first.await.expect("first"), ActivityOutcome::Reposted);
    runtime
}

#[tokio::test]
async fn a_message_sent_while_the_sticky_posts_gets_the_sticky_below_it() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let _runtime = message_during_the_first_repost(&discord, db.pool()).await;
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_eq!(discord.posts().len(), 2);
            assert_eq!(discord.live_ids(), ["9000000000000000101"]);
        })
    })
    .await;
}

#[tokio::test]
async fn a_repost_that_overtakes_the_wait_still_leaves_the_sticky_last() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = message_during_the_first_repost(&discord, db.pool()).await;
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            let overtakes = message_at(&runtime, sent_after(0)).await;
            assert_eq!(overtakes, ActivityOutcome::Reposted);
            let last = message_at(&runtime, sent_after(1)).await;
            assert_eq!(last, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(7)).await;
            assert_eq!(discord.posts().len(), 3, "one repost for the last message");
            assert_eq!(discord.live_ids(), ["9000000000000000102"]);
        })
    })
    .await;
}

#[tokio::test]
async fn a_removed_sticky_or_a_stopped_bot_posts_nothing_after_the_cooldown() {
    for stop in [false, true] {
        fixture(move |db| {
            Box::pin(async move {
                one_second_cooldown(db.pool()).await;
                let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
                let runtime = discord.runtime(db.pool().clone());
                let guard = runtime.dispatch_guard();
                assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
                assert_eq!(activity(&runtime, 2).await, ActivityOutcome::Held);
                if stop {
                    drop(guard);
                } else {
                    let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
                    runtime.on_interaction(&remove).await;
                    assert!(discord.live_ids().is_empty(), "the sticky is gone");
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                assert_eq!(discord.posts().len(), 1, "stopped: {stop}");
            })
        })
        .await;
    }
}

/// #3506: Discord can deliver an old message again.
#[tokio::test]
async fn an_old_message_delivered_late_leaves_the_sticky_alone() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let old = OLD.parse::<u64>().expect("id") - 1;
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            assert_eq!(message_at(&runtime, old).await, ActivityOutcome::Held);
            assert!(discord.posts().is_empty(), "the sticky is already below it");

            assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
            assert_eq!(message_at(&runtime, old).await, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(discord.posts().len(), 1, "no delayed repost either");
        })
    })
    .await;
}

async fn assert_locked(pool: &PgPool) {
    let later = now_millis_for_test() + 120_000;
    let grant = store::claim_sticky_post(pool, GUILD_S, CHANNEL_S, "probe", later)
        .await
        .expect("claim probe");
    assert!(grant.is_none(), "an unclear post keeps the sticky locked");
}

fn assert_own_nonces(discord: &Discord, posts: usize) {
    let sent = discord.posts();
    let nonces: BTreeSet<String> = sent.iter().map(|post| post["nonce"].to_string()).collect();
    assert_eq!((sent.len(), nonces.len()), (posts, posts), "{sent:?}");
}

async fn answer_the_delayed_repost(
    discord: &Discord,
    pool: &PgPool,
) -> (Arc<CommandRuntime>, usize) {
    one_second_cooldown(pool).await;
    let runtime = discord.runtime(pool.clone());
    let owners = Arc::strong_count(&runtime);
    assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
    assert_eq!(activity(&runtime, 2).await, ActivityOutcome::Held);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(discord.posts().len(), 2, "the delayed repost was sent");
    (runtime, owners)
}

#[tokio::test]
async fn a_delayed_repost_with_a_lost_answer_is_never_sent_again() {
    fixture(|db| {
        Box::pin(async move {
            let script = vec![FirstPost::Confirm, FirstPost::LostResponse];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let (runtime, owners) = answer_the_delayed_repost(&discord, db.pool()).await;
            assert_eq!(activity(&runtime, 3).await, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 2);
            assert_eq!(discord.live_ids(), [ORPHAN, "9000000000000000101"]);
            assert_eq!(
                Arc::strong_count(&runtime),
                owners,
                "a locked sticky is not polled"
            );
            assert_eq!(runtime.sticky_channels(), 0);
            assert_locked(db.pool()).await;

            let peer = db.independent_pool().await.expect("restart pool");
            let restarted = discord.runtime(peer.clone());
            assert_eq!(activity(&restarted, 4).await, ActivityOutcome::Held);
            assert_own_nonces(&discord, 2);
            drop(restarted);
            peer.close().await;
        })
    })
    .await;
}

#[tokio::test]
async fn a_refused_delayed_repost_waits_for_the_next_message() {
    fixture(|db| {
        Box::pin(async move {
            let script = vec![FirstPost::Confirm, FirstPost::Rejected];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let (runtime, owners) = answer_the_delayed_repost(&discord, db.pool()).await;
            let released = row(db.pool()).await.expect("row");
            assert_eq!(released["delivery_uncertain"], false);
            assert_eq!(released["claim_token"], serde_json::Value::Null);
            assert_eq!(released["last_message_id"], ORPHAN);
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(discord.posts().len(), 2, "no retry without a new message");
            assert_eq!(Arc::strong_count(&runtime), owners, "and no wait for one");
            assert_eq!(runtime.sticky_channels(), 0);

            assert_eq!(activity(&runtime, 3).await, ActivityOutcome::Reposted);
            assert_own_nonces(&discord, 3);
            assert_eq!(discord.live_ids(), ["9000000000000000102"]);
        })
    })
    .await;
}

async fn message_waiting_for_the_first_post(
    discord: &Discord,
    runtime: &Arc<CommandRuntime>,
) -> JoinHandle<ActivityOutcome> {
    let first = {
        let runtime = runtime.clone();
        tokio::spawn(async move { message_at(&runtime, sent_after(0) - 1).await })
    };
    discord.entered().await;
    let waiting = message_at(runtime, sent_after(0)).await;
    assert_eq!(waiting, ActivityOutcome::Held);
    first
}

#[tokio::test]
async fn a_message_waiting_for_a_post_that_ends_too_late_sends_nothing() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            let owners = Arc::strong_count(&runtime);
            let first = message_waiting_for_the_first_post(&discord, &runtime).await;
            let timed_out = first.await.expect("first");
            assert_eq!(timed_out, ActivityOutcome::Held);
            discord.finish.notify_one();
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 1);
            assert_eq!(discord.live_ids(), [OLD, ORPHAN]);
            assert_eq!(Arc::strong_count(&runtime), owners, "one look, no polling");
            assert_eq!(runtime.sticky_channels(), 0);
            assert_not_replaced(db.pool()).await;
        })
    })
    .await;
}

fn unhurried_runtime(discord: &Discord, pool: &PgPool) -> Arc<CommandRuntime> {
    runtime_with(pool, executor_at(discord.origin.clone()))
}

#[tokio::test]
async fn a_message_waiting_for_a_refused_post_gets_one_new_post() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::HeldThenRejected, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let first = message_waiting_for_the_first_post(&discord, &runtime).await;
            discord.finish.notify_one();
            assert_eq!(first.await.expect("first"), ActivityOutcome::Held);
            assert_eq!(discord.live_ids(), [OLD], "Discord refused the first post");
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 2);
            assert_eq!(discord.live_ids(), ["9000000000000000101"]);
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_waiting_for_an_unrecorded_post_needs_the_deletion_confirmed() {
    for deleted in [true, false] {
        fixture(move |db| {
            Box::pin(async move {
                one_second_cooldown(db.pool()).await;
                fail_first_record(db.pool()).await;
                let cleanup = if deleted {
                    Cleanup::Deleted
                } else {
                    Cleanup::Forbidden
                };
                let discord = Discord::start(FirstPost::Held, cleanup).await;
                let runtime = unhurried_runtime(&discord, db.pool());
                let first = message_waiting_for_the_first_post(&discord, &runtime).await;
                discord.finish.notify_one();
                assert_eq!(first.await.expect("first"), ActivityOutcome::Held);
                tokio::time::sleep(Duration::from_secs(8)).await;
                if deleted {
                    assert_own_nonces(&discord, 2);
                    assert_eq!(discord.live_ids(), ["9000000000000000101"]);
                } else {
                    assert_own_nonces(&discord, 1);
                    assert_eq!(discord.live_ids(), [OLD, ORPHAN]);
                    assert_not_replaced(db.pool()).await;
                }
            })
        })
        .await;
    }
}

#[tokio::test]
async fn a_bot_stopped_during_a_delayed_repost_never_sends_it_again() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let script = vec![FirstPost::Confirm, FirstPost::Held];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let guard = runtime.dispatch_guard();
            assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
            discord.entered().await;
            assert_eq!(activity(&runtime, 2).await, ActivityOutcome::Held);
            discord.entered().await;
            drop(guard);
            discord.finish.notify_one();

            let peer = db.independent_pool().await.expect("restart pool");
            let restarted = unhurried_runtime(&discord, &peer);
            assert_eq!(activity(&restarted, 3).await, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 2);
            assert_eq!(discord.live_ids(), [ORPHAN, "9000000000000000101"]);
            assert_eq!(row(&peer).await.expect("row")["last_message_id"], ORPHAN);
            assert_locked(&peer).await;
            drop(restarted);
            peer.close().await;
        })
    })
    .await;
}

async fn say(discord: &Discord, runtime: &Arc<CommandRuntime>) -> (u64, ActivityOutcome) {
    let id = discord.next_id();
    (id, message_at(runtime, id).await)
}

async fn say_and_hold_the_post(
    discord: &Discord,
    runtime: &Arc<CommandRuntime>,
) -> JoinHandle<ActivityOutcome> {
    let id = discord.next_id();
    let runtime = runtime.clone();
    let post = tokio::spawn(async move { message_at(&runtime, id).await });
    discord.entered().await;
    post
}

fn assert_only_sticky_is_below(discord: &Discord, last_message: u64) {
    let live = discord.live_ids();
    assert_eq!(live.len(), 1, "one live sticky: {live:?}");
    let sticky: u64 = live[0].parse().expect("sticky id");
    assert!(
        sticky > last_message,
        "the sticky {sticky} is above the last message {last_message}"
    );
}

const POST_WAIT: Duration = Duration::from_secs(5);
const LANE_GAP: Duration = Duration::from_millis(25);
const REFUSED_WAIT: Duration = Duration::from_millis(REFUSED_STICKY_WAIT_MS);

struct Overlap {
    runtime: Arc<CommandRuntime>,
    idle: usize,
    later_post: JoinHandle<ActivityOutcome>,
    last_message: u64,
    older_wait_over: Instant,
}

async fn older_wait_ends_during_a_later_post(
    discord: &Discord,
    runtime: Arc<CommandRuntime>,
) -> Overlap {
    let idle = Arc::strong_count(&runtime);
    let first_post = say_and_hold_the_post(discord, &runtime).await;
    let before_wait = Instant::now();
    assert_eq!(say(discord, &runtime).await.1, ActivityOutcome::Held);
    let older_wait_over = Instant::now() + POST_WAIT;
    discord.finish.notify_one();
    first_post.await.expect("first post");

    tokio::time::sleep_until(before_wait + Duration::from_secs(3)).await;
    let later_post = say_and_hold_the_post(discord, &runtime).await;
    let mut last_message = 0;
    for _ in 0..5 {
        let (id, outcome) = say(discord, &runtime).await;
        assert_eq!(outcome, ActivityOutcome::Held);
        last_message = id;
    }
    assert!(
        Instant::now() < before_wait + POST_WAIT,
        "the messages came in before the older wait was over"
    );
    tokio::time::sleep_until(older_wait_over + Duration::from_millis(500)).await;
    assert!(!later_post.is_finished(), "the later post is unanswered");
    Overlap {
        runtime,
        idle,
        later_post,
        last_message,
        older_wait_over,
    }
}

async fn the_last_message_gets_the_sticky_below_it(first_post: FirstPost, pool: &PgPool) {
    let discord = Discord::scripted(vec![first_post, FirstPost::Held], Cleanup::Deleted).await;
    let runtime = unhurried_runtime(&discord, pool);
    let overlap = older_wait_ends_during_a_later_post(&discord, runtime).await;
    discord.finish.notify_one();
    let later_post = overlap.later_post.await.expect("later post");
    assert_eq!(later_post, ActivityOutcome::Reposted);
    tokio::time::sleep_until(overlap.older_wait_over + Duration::from_secs(8)).await;
    assert_only_sticky_is_below(&discord, overlap.last_message);
    assert_own_nonces(&discord, 3);
    assert_eq!(Arc::strong_count(&overlap.runtime), overlap.idle);
    assert_eq!(overlap.runtime.sticky_channels(), 0);
}

#[tokio::test]
async fn messages_during_a_later_post_survive_the_end_of_an_older_wait() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            the_last_message_gets_the_sticky_below_it(FirstPost::Held, db.pool()).await;
        })
    })
    .await;
}

#[tokio::test]
async fn messages_during_a_later_post_survive_with_the_default_cooldown() {
    fixture(|db| {
        Box::pin(async move {
            let refused = FirstPost::HeldThenRejected;
            the_last_message_gets_the_sticky_below_it(refused, db.pool()).await;
        })
    })
    .await;
}

struct LateSave {
    runtime: Arc<CommandRuntime>,
    idle: usize,
    post: JoinHandle<ActivityOutcome>,
    wait: tokio::task::AbortHandle,
    last_message: u64,
    lock: sqlx::Transaction<'static, sqlx::Postgres>,
}

async fn post_with_a_late_save(discord: &Discord, pool: &PgPool, lock: &'static str) -> LateSave {
    let runtime = unhurried_runtime(discord, pool);
    let idle = Arc::strong_count(&runtime);
    let post = say_and_hold_the_post(discord, &runtime).await;
    let (last_message, outcome) = say(discord, &runtime).await;
    assert_eq!(outcome, ActivityOutcome::Held);
    let wait = runtime.sticky_wait_handle(CHANNEL);
    let mut held = pool.begin().await.expect("lock transaction");
    sqlx::query(lock)
        .execute(&mut *held)
        .await
        .expect("hold the save");
    tokio::time::sleep(CONFIRM_AFTER).await;
    discord.finish.notify_one();
    queries_wait_for_the_lock(pool, 1).await;
    LateSave {
        runtime,
        idle,
        post,
        wait,
        last_message,
        lock: held,
    }
}

async fn queries_wait_for_the_lock(pool: &PgPool, expected: i64) {
    let waiting = "SELECT count(*) FROM pg_stat_activity
                    WHERE datname = current_database() AND wait_event_type = 'Lock'";
    let reached = async {
        while sqlx::query_scalar::<_, i64>(waiting)
            .fetch_one(pool)
            .await
            .expect("waiting queries")
            != expected
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(2 * POST_WAIT, reached)
        .await
        .expect("the queries reach the lock");
}

async fn the_wait_ends_before_the_save(
    wait: &tokio::task::AbortHandle,
    post: &JoinHandle<ActivityOutcome>,
) {
    let over = async {
        while !wait.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(2 * POST_WAIT, over)
        .await
        .expect("the wait ends");
    assert!(!post.is_finished(), "the post is not saved yet");
}

async fn saved_late_the_sticky_still_ends_up_last(discord: &Discord, late: LateSave) {
    late.lock.commit().await.expect("let the bot save");
    let post = late.post.await.expect("first post");
    assert_eq!(post, ActivityOutcome::Reposted);
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_only_sticky_is_below(discord, late.last_message);
    assert_own_nonces(discord, 2);
    assert_eq!(Arc::strong_count(&late.runtime), late.idle);
    assert_eq!(late.runtime.sticky_channels(), 0);
}

const CONFIRM_AFTER: Duration = Duration::from_secs(3);
const LOCK_THE_ROW: &str = "SELECT 1 FROM sticky_messages FOR UPDATE";

#[tokio::test]
async fn a_message_whose_wait_ends_before_the_post_is_saved_gets_the_sticky_below_it() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let late = post_with_a_late_save(&discord, db.pool(), LOCK_THE_ROW).await;
            the_wait_ends_before_the_save(&late.wait, &late.post).await;
            saved_late_the_sticky_still_ends_up_last(&discord, late).await;
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_that_looks_while_the_post_is_saved_gets_the_sticky_below_it() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let allow_reads = "LOCK TABLE sticky_messages IN SHARE MODE";
            let late = post_with_a_late_save(&discord, db.pool(), allow_reads).await;
            queries_wait_for_the_lock(db.pool(), 2).await;
            saved_late_the_sticky_still_ends_up_last(&discord, late).await;
        })
    })
    .await;
}

async fn say_in(
    discord: &Discord,
    runtime: &Arc<CommandRuntime>,
    channel: u64,
) -> (u64, ActivityOutcome) {
    let id = discord.next_id();
    (id, message_in(runtime, channel, id).await)
}

fn messages_in(channel: u64) -> String {
    format!("/api/v10/channels/{channel}/messages")
}

async fn add_a_sticky_in(discord: &Discord, pool: &PgPool, channel: u64) {
    {
        let mut state = discord.state.lock().expect("state");
        state.more_channels.insert(messages_in(channel));
    }
    put_sticky(pool, &channel.to_string(), 2).await;
}

async fn nothing_is_running(runtime: &Arc<CommandRuntime>, idle: usize) {
    let over = async {
        while Arc::strong_count(runtime) > idle {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), over)
        .await
        .expect("all work ends");
}

async fn assert_sticky_is_last_in(discord: &Discord, pool: &PgPool, channel: u64, message: u64) {
    let sticky: String =
        sqlx::query_scalar("SELECT last_message_id FROM sticky_messages WHERE channel_id = $1")
            .bind(channel.to_string())
            .fetch_one(pool)
            .await
            .expect("saved sticky");
    assert!(discord.live_ids().contains(&sticky), "{sticky} is live");
    let posted_in = discord.state.lock().expect("state").posted_in[&sticky].clone();
    assert_eq!(posted_in, messages_in(channel));
    let sticky: u64 = sticky.parse().expect("sticky id");
    assert!(
        sticky > message,
        "in {channel} the sticky {sticky} is above the last message {message}"
    );
}

#[tokio::test]
async fn channels_without_work_leave_nothing_in_memory() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let idle = Arc::strong_count(&runtime);
            for done in [0, 40, 80] {
                let mut kept = Vec::new();
                for channel in 10_000 + done..10_040 + done {
                    add_a_sticky_in(&discord, db.pool(), channel).await;
                    let first = say_in(&discord, &runtime, channel).await.1;
                    assert_eq!(first, ActivityOutcome::Reposted);
                    let (last, second) = say_in(&discord, &runtime, channel).await;
                    assert_eq!(second, ActivityOutcome::Held);
                    if channel % 2 == 0 {
                        kept.push((channel, last));
                    } else {
                        let remove = slash("sticky-remove", Some(channel), Vec::new());
                        runtime.on_interaction(&remove).await;
                    }
                }
                nothing_is_running(&runtime, idle).await;
                for (channel, last) in kept {
                    assert_sticky_is_last_in(&discord, db.pool(), channel, last).await;
                }
                let channels = done + 40;
                assert_own_nonces(&discord, channels as usize * 3 / 2);
                assert_eq!(
                    runtime.sticky_channels(),
                    0,
                    "left after {channels} channels"
                );
            }
        })
    })
    .await;
}

#[tokio::test]
async fn a_later_post_with_a_lost_answer_is_never_sent_again() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let script = vec![FirstPost::Held, FirstPost::HeldThenLost];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let overlap = older_wait_ends_during_a_later_post(&discord, runtime).await;
            discord.finish.notify_one();
            let later_post = overlap.later_post.await.expect("later post");
            assert_eq!(later_post, ActivityOutcome::Held);
            tokio::time::sleep_until(overlap.older_wait_over + Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 2);
            assert_eq!(
                discord.live_ids().len(),
                2,
                "the old and the unclear sticky"
            );
            assert_eq!(
                Arc::strong_count(&overlap.runtime),
                overlap.idle,
                "a locked sticky is not polled"
            );
            assert_eq!(overlap.runtime.sticky_channels(), 0);
            assert_locked(db.pool()).await;

            let peer = db.independent_pool().await.expect("restart pool");
            let restarted = unhurried_runtime(&discord, &peer);
            assert_eq!(say(&discord, &restarted).await.1, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_own_nonces(&discord, 2);
            drop(restarted);
            peer.close().await;
        })
    })
    .await;
}

#[tokio::test]
async fn messages_to_a_locked_sticky_do_not_keep_it_polled() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            let idle = Arc::strong_count(&runtime);
            let first_post = say_and_hold_the_post(&discord, &runtime).await;
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Held);
            assert_eq!(first_post.await.expect("timed out"), ActivityOutcome::Held);
            for _ in 0..5 {
                assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Held);
            }
            assert_eq!(Arc::strong_count(&runtime), idle + 1, "one shared wait");
            tokio::time::sleep(2 * POST_WAIT + Duration::from_secs(1)).await;
            assert_eq!(Arc::strong_count(&runtime), idle, "and it ends");
            assert_eq!(runtime.sticky_channels(), 0);
            assert_own_nonces(&discord, 1);
            assert_locked(db.pool()).await;
        })
    })
    .await;
}

#[tokio::test]
async fn removing_the_sticky_or_stopping_the_bot_ends_the_second_wait() {
    for stop in [false, true] {
        fixture(move |db| {
            Box::pin(async move {
                one_second_cooldown(db.pool()).await;
                let script = vec![FirstPost::Held, FirstPost::Held];
                let discord = Discord::scripted(script, Cleanup::Deleted).await;
                let runtime = unhurried_runtime(&discord, db.pool());
                let overlap = older_wait_ends_during_a_later_post(&discord, runtime).await;
                discord.finish.notify_one();
                overlap.later_post.await.expect("later post");
                if stop {
                    drop(overlap.runtime.dispatch_guard());
                } else {
                    let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
                    overlap.runtime.on_interaction(&remove).await;
                    assert!(discord.live_ids().is_empty(), "the sticky is gone");
                }
                tokio::time::sleep_until(overlap.older_wait_over + Duration::from_secs(8)).await;
                assert_own_nonces(&discord, 2);
                assert_eq!(Arc::strong_count(&overlap.runtime), overlap.idle);
                assert_eq!(overlap.runtime.sticky_channels(), 0);
            })
        })
        .await;
    }
}

#[tokio::test]
async fn a_message_during_a_post_with_the_default_cooldown_moves_the_sticky_once() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let idle = Arc::strong_count(&runtime);
            let first_post = say_and_hold_the_post(&discord, &runtime).await;
            let (last, outcome) = say(&discord, &runtime).await;
            assert_eq!(outcome, ActivityOutcome::Held);
            discord.finish.notify_one();
            assert_eq!(first_post.await.expect("post"), ActivityOutcome::Reposted);
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_only_sticky_is_below(&discord, last);
            assert_own_nonces(&discord, 2);
            assert_eq!(Arc::strong_count(&runtime), idle);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_sent_before_the_post_but_delivered_during_it_moves_nothing() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let idle = Arc::strong_count(&runtime);
            let slow = discord.next_id();
            let first_post = say_and_hold_the_post(&discord, &runtime).await;
            assert_eq!(message_at(&runtime, slow).await, ActivityOutcome::Held);
            discord.finish.notify_one();
            assert_eq!(first_post.await.expect("post"), ActivityOutcome::Reposted);
            tokio::time::sleep(Duration::from_secs(7)).await;
            assert_only_sticky_is_below(&discord, slow);
            assert_own_nonces(&discord, 1);
            assert_eq!(Arc::strong_count(&runtime), idle);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

fn runtime_on(
    discord: &Discord,
    pool: &PgPool,
    lane: Arc<dyn SendAdmission>,
) -> Arc<CommandRuntime> {
    let origin = Some(discord.origin.clone());
    let executor = ActionExecutor::with_admission("test-token".into(), origin, lane)
        .expect("governed loopback executor");
    runtime_with(pool, executor)
}

#[tokio::test]
async fn a_later_post_refused_late_gets_one_new_post() {
    for refusal in [FirstPost::HeldThenRejected, FirstPost::HeldThenRateLimited] {
        fixture(move |db| {
            Box::pin(async move {
                one_second_cooldown(db.pool()).await;
                let script = vec![FirstPost::Held, refusal];
                let discord = Discord::scripted(script, Cleanup::Deleted).await;
                let runtime = discord.production_lane_runtime(db.pool());
                let overlap = older_wait_ends_during_a_later_post(&discord, runtime).await;
                discord.finish.notify_one();
                let later_post = overlap.later_post.await.expect("later post");
                assert_eq!(later_post, ActivityOutcome::Held);
                tokio::time::sleep_until(overlap.older_wait_over + Duration::from_secs(8)).await;
                assert_only_sticky_is_below(&discord, overlap.last_message);
                assert_own_nonces(&discord, 3);
                assert_eq!(Arc::strong_count(&overlap.runtime), overlap.idle);
                assert_eq!(overlap.runtime.sticky_channels(), 0);
            })
        })
        .await;
    }
}

#[tokio::test]
async fn a_rate_limited_delayed_repost_is_made_after_the_limit() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let script = vec![FirstPost::Confirm, FirstPost::RateLimited];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let runtime = discord.production_lane_runtime(db.pool());
            let idle = Arc::strong_count(&runtime);
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Reposted);
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_own_nonces(&discord, 2);

            let limit = limit_ends_at(db.pool()).await;
            let (last, too_early) = say(&discord, &runtime).await;
            assert_eq!(too_early, ActivityOutcome::Held);
            assert!(now_millis_for_test() < limit, "the limit is still on");
            assert_own_nonces(&discord, 2);
            let released = row(db.pool()).await.expect("row");
            assert_eq!(released["delivery_uncertain"], false);
            assert_eq!(released["claim_token"], serde_json::Value::Null);

            sleep_until_ms(limit).await;
            assert_own_nonces(&discord, 2);
            nothing_is_running(&runtime, idle).await;
            assert_only_sticky_is_below(&discord, last);
            assert_own_nonces(&discord, 3);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[tokio::test]
async fn a_burst_during_a_late_save_moves_the_sticky_once() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let mut late = post_with_a_late_save(&discord, db.pool(), LOCK_THE_ROW).await;
            for _ in 0..5 {
                let (id, outcome) = say(&discord, &late.runtime).await;
                assert_eq!(outcome, ActivityOutcome::Held);
                late.last_message = id;
            }
            tokio::time::sleep(POST_WAIT - CONFIRM_AFTER + Duration::from_millis(500)).await;
            assert!(!late.post.is_finished(), "the post is not saved yet");
            saved_late_the_sticky_still_ends_up_last(&discord, late).await;
        })
    })
    .await;
}

#[tokio::test]
async fn an_old_message_delivered_during_a_late_save_moves_nothing() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let runtime = unhurried_runtime(&discord, db.pool());
            let idle = Arc::strong_count(&runtime);
            let slow = discord.next_id();
            let post = say_and_hold_the_post(&discord, &runtime).await;
            assert_eq!(message_at(&runtime, slow).await, ActivityOutcome::Held);
            let mut lock = db.pool().begin().await.expect("lock transaction");
            sqlx::query(LOCK_THE_ROW)
                .execute(&mut *lock)
                .await
                .expect("hold the save");
            tokio::time::sleep(CONFIRM_AFTER).await;
            discord.finish.notify_one();
            tokio::time::sleep(POST_WAIT - CONFIRM_AFTER + Duration::from_millis(500)).await;
            assert!(!post.is_finished(), "the post is not saved yet");
            lock.commit().await.expect("let the bot save");
            assert_eq!(post.await.expect("post"), ActivityOutcome::Reposted);
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_only_sticky_is_below(&discord, slow);
            assert_own_nonces(&discord, 1);
            assert_eq!(Arc::strong_count(&runtime), idle);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[tokio::test]
async fn a_late_save_that_fails_needs_the_deletion_confirmed() {
    for deleted in [true, false] {
        fixture(move |db| {
            Box::pin(async move {
                refuse_to_save(db.pool(), "9000000000000000101").await;
                let cleanup = if deleted {
                    Cleanup::Deleted
                } else {
                    Cleanup::Forbidden
                };
                let discord = Discord::start(FirstPost::Held, cleanup).await;
                let late = post_with_a_late_save(&discord, db.pool(), LOCK_THE_ROW).await;
                the_wait_ends_before_the_save(&late.wait, &late.post).await;
                late.lock.commit().await.expect("let the bot save");
                assert_eq!(late.post.await.expect("post"), ActivityOutcome::Held);
                tokio::time::sleep(Duration::from_secs(8)).await;
                assert_eq!(Arc::strong_count(&late.runtime), late.idle);
                assert_eq!(late.runtime.sticky_channels(), 0);
                if deleted {
                    assert_only_sticky_is_below(&discord, late.last_message);
                    assert_own_nonces(&discord, 2);
                } else {
                    assert_own_nonces(&discord, 1);
                    assert_locked(db.pool()).await;
                }
            })
        })
        .await;
    }
}

#[tokio::test]
async fn an_administrator_who_changes_the_sticky_during_a_late_save_wins() {
    for remove in [false, true] {
        fixture(move |db| {
            Box::pin(async move {
                let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
                let runtime = unhurried_runtime(&discord, db.pool());
                let idle = Arc::strong_count(&runtime);
                let post = say_and_hold_the_post(&discord, &runtime).await;
                let (last, outcome) = say(&discord, &runtime).await;
                assert_eq!(outcome, ActivityOutcome::Held);
                let wait = runtime.sticky_wait_handle(CHANNEL);
                let mut lock = db.pool().begin().await.expect("lock transaction");
                sqlx::query(LOCK_THE_ROW)
                    .execute(&mut *lock)
                    .await
                    .expect("hold the save");
                let body = CommandOptionValue::String("administrator replacement".into());
                let command = if remove {
                    slash("sticky-remove", Some(CHANNEL), Vec::new())
                } else {
                    slash("sticky", Some(CHANNEL), vec![option("body", body)])
                };
                tokio::time::sleep(CONFIRM_AFTER).await;
                let admin = {
                    let runtime = runtime.clone();
                    tokio::spawn(async move {
                        runtime.on_interaction(&command).await;
                    })
                };
                queries_wait_for_the_lock(db.pool(), 1).await;
                discord.finish.notify_one();
                queries_wait_for_the_lock(db.pool(), 2).await;
                the_wait_ends_before_the_save(&wait, &post).await;
                assert!(!admin.is_finished(), "the administrator is still waiting");
                lock.commit().await.expect("let both save");
                admin.await.expect("administrator command");
                assert_eq!(post.await.expect("post"), ActivityOutcome::Held);
                tokio::time::sleep(Duration::from_secs(8)).await;
                assert_eq!(Arc::strong_count(&runtime), idle);
                assert_eq!(runtime.sticky_channels(), 0);
                if remove {
                    assert!(discord.live_ids().is_empty(), "the sticky is gone");
                    assert_own_nonces(&discord, 1);
                } else {
                    assert_only_sticky_is_below(&discord, last);
                    assert_own_nonces(&discord, 2);
                    let sent = discord.posts();
                    assert_eq!(sent[1]["content"], "administrator replacement");
                }
            })
        })
        .await;
    }
}

#[tokio::test]
async fn a_bot_stopped_during_a_late_save_posts_nothing_more() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Held, Cleanup::Deleted).await;
            let late = post_with_a_late_save(&discord, db.pool(), LOCK_THE_ROW).await;
            the_wait_ends_before_the_save(&late.wait, &late.post).await;
            drop(late.runtime.dispatch_guard());
            late.lock.commit().await.expect("let the bot save");
            late.post.await.expect("post");
            assert_eq!(Arc::strong_count(&late.runtime), late.idle);
            assert_eq!(late.runtime.sticky_channels(), 0);
            let during_stop = say(&discord, &late.runtime).await.1;
            assert_eq!(during_stop, ActivityOutcome::Held);
            assert_eq!(Arc::strong_count(&late.runtime), late.idle, "no new wait");
            assert_eq!(late.runtime.sticky_channels(), 0);
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_own_nonces(&discord, 1);
        })
    })
    .await;
}

#[tokio::test]
async fn busy_channels_end_with_the_sticky_last_and_nothing_in_memory() {
    fixture(|db| {
        Box::pin(async move {
            sqlx::raw_sql(
                "CREATE FUNCTION save_slowly() RETURNS trigger AS $$
                 BEGIN PERFORM pg_sleep(random() * 1.2); RETURN NEW; END; $$ LANGUAGE plpgsql;
                 CREATE TRIGGER save_slowly BEFORE UPDATE ON sticky_messages FOR EACH ROW
                 WHEN (NEW.last_message_id IS DISTINCT FROM OLD.last_message_id)
                 EXECUTE FUNCTION save_slowly();",
            )
            .execute(db.pool())
            .await
            .expect("slow saves");
            let discord = Arc::new(Discord::start(FirstPost::Confirm, Cleanup::Deleted).await);
            let runtime = unhurried_runtime(&discord, db.pool());
            let idle = Arc::strong_count(&runtime);
            let channels = 20_000..20_008_u64;
            let mut messages = JoinSet::new();
            for channel in channels.clone() {
                add_a_sticky_in(&discord, db.pool(), channel).await;
                for number in 0..12 {
                    let (discord, runtime) = (discord.clone(), runtime.clone());
                    messages.spawn(async move {
                        let at = (number * 211 + channel * 97) % 3_000;
                        tokio::time::sleep(Duration::from_millis(at)).await;
                        (channel, say_in(&discord, &runtime, channel).await.0)
                    });
                }
            }
            let mut last = BTreeMap::new();
            while let Some(sent) = messages.join_next().await {
                let (channel, id) = sent.expect("message");
                let newest = last.entry(channel).or_insert(id);
                *newest = id.max(*newest);
            }
            nothing_is_running(&runtime, idle).await;
            for (channel, last) in last {
                assert_sticky_is_last_in(&discord, db.pool(), channel, last).await;
            }
            let live = discord.live_ids().len();
            assert_eq!(live, 1 + channels.count(), "one sticky in each channel");
            assert_own_nonces(&discord, discord.posts().len());
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[derive(Default)]
struct QueryGate {
    /// Count repost queries only. Exclude queries from the old-message cleanup task.
    queries: AtomicUsize,
    clean_up: OnceLock<tokio::task::Id>,
    stop_at: AtomicUsize,
    stopped: Notify,
    go_on: Notify,
}

impl QueryGate {
    async fn pool(self: &Arc<Self>, db: &TestDatabase) -> PgPool {
        const CONNECTIONS: u32 = 5;
        let gate = self.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(CONNECTIONS)
            .before_acquire(move |_, _| {
                let gate = gate.clone();
                Box::pin(async move {
                    if tokio::task::try_id().is_some_and(|id| gate.clean_up.get() == Some(&id)) {
                        return Ok(true);
                    }
                    let query = gate.queries.fetch_add(1, Ordering::SeqCst) + 1;
                    if query == gate.stop_at.load(Ordering::SeqCst) {
                        gate.stopped.notify_one();
                        gate.go_on.notified().await;
                    }
                    Ok(true)
                })
            })
            .connect_with(db.pool().connect_options().as_ref().clone())
            .await
            .expect("pool with a gate");
        let mut open = Vec::new();
        for _ in 0..CONNECTIONS {
            open.push(pool.acquire().await.expect("connection"));
        }
        drop(open);
        while pool.num_idle() < CONNECTIONS as usize {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pool
    }

    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}

const LOOK: usize = 1;
const CLAIM: usize = 2;

struct Overtaken {
    runtime: Arc<CommandRuntime>,
    gate: Arc<QueryGate>,
    idle: usize,
    older_post: JoinHandle<ActivityOutcome>,
    newest: u64,
}

async fn an_older_post_overtakes_the_newest_message(
    discord: &Discord,
    db: &TestDatabase,
    stopped: usize,
) -> Overtaken {
    one_second_cooldown(db.pool()).await;
    let gate = Arc::new(QueryGate::default());
    let runtime = unhurried_runtime(discord, &gate.pool(db).await);
    let idle = Arc::strong_count(&runtime);
    assert_eq!(say(discord, &runtime).await.1, ActivityOutcome::Reposted);
    discord.entered().await;
    let older = discord.next_id();

    let clean_up = runtime
        .sticky_cleanup_task()
        .expect("it runs since the first repost");
    gate.clean_up.set(clean_up).expect("one clean-up task");
    let before = gate.queries();
    gate.stop_at.store(before + 1 + stopped, Ordering::SeqCst);
    let (newest, outcome) = say(discord, &runtime).await;
    assert_eq!(outcome, ActivityOutcome::Held);
    tokio::time::timeout(Duration::from_secs(10), gate.stopped.notified())
        .await
        .expect("the wait is over");
    assert_eq!(gate.queries(), before + 1 + stopped);

    let late = runtime.clone();
    let older_post = tokio::spawn(async move { message_at(&late, older).await });
    discord.entered().await;
    assert_eq!(Arc::strong_count(&runtime), idle + 2, "both are at work");
    gate.go_on.notify_one();
    nothing_is_running(&runtime, idle + 1).await;
    assert!(!older_post.is_finished(), "the older post is unanswered");
    assert_own_nonces(discord, 2);
    let looks_and_claims = gate.queries() - before - 1;
    let what = "each looked once and claimed once, the older one started its post in the lane, \
                and the other one asked whether that claim still waits";
    assert_eq!(looks_and_claims, 6, "{what}");
    Overtaken {
        runtime,
        gate,
        idle,
        older_post,
        newest,
    }
}

struct Quiet {
    newest: u64,
    seen: [(usize, usize); 4],
    running: usize,
    channels: usize,
}

impl Quiet {
    async fn after_the_answer(discord: &Discord, race: Overtaken) -> Self {
        discord.finish.notify_one();
        let older = race.older_post.await.expect("older post");
        assert_eq!(older, ActivityOutcome::Held);
        let mut seen = [(race.gate.queries(), discord.posts().len()); 4];
        let second = Duration::from_secs(1);
        for (at, wait) in [(1, POST_WAIT - second), (2, 3 * second), (3, 2 * POST_WAIT)] {
            tokio::time::sleep(wait).await;
            seen[at] = (race.gate.queries(), discord.posts().len());
        }
        Self {
            newest: race.newest,
            seen,
            running: Arc::strong_count(&race.runtime) - race.idle,
            channels: race.runtime.sticky_channels(),
        }
    }

    fn assert_at_most_one_look(&self) {
        let [answer, before, after, later] = self.seen;
        assert_eq!(answer, before, "nothing happens until the wait is over");
        assert_eq!(after, later, "and nothing after it");
        assert_eq!((self.running, self.channels), (0, 0), "nothing is left");
    }
}

async fn refused_it_is_replaced_once(stopped: usize) {
    fixture(move |db| {
        Box::pin(async move {
            let script = vec![FirstPost::Confirm, FirstPost::HeldThenRejected];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let race = an_older_post_overtakes_the_newest_message(&discord, db, stopped).await;
            let quiet = Quiet::after_the_answer(&discord, race).await;
            assert_only_sticky_is_below(&discord, quiet.newest);
            assert_own_nonces(&discord, 3);
            let saved = row(db.pool()).await.expect("sticky");
            assert_eq!(saved["last_message_id"], discord.live_ids()[0]);
            assert_eq!(saved["claim_token"], serde_json::Value::Null);
            assert_eq!(saved["delivery_uncertain"], false);
            quiet.assert_at_most_one_look();
        })
    })
    .await;
}

async fn unclear_it_stays_locked(stopped: usize) {
    fixture(move |db| {
        Box::pin(async move {
            let script = vec![FirstPost::Confirm, FirstPost::HeldThenLost];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let race = an_older_post_overtakes_the_newest_message(&discord, db, stopped).await;
            let before = row(db.pool()).await.expect("sticky");
            let quiet = Quiet::after_the_answer(&discord, race).await;
            assert_own_nonces(&discord, 2);
            let live = discord.live_ids();
            assert_eq!(live.len(), 2, "the old sticky and the unclear post");
            assert_eq!(row(db.pool()).await.expect("sticky"), before);
            assert_eq!(before["last_message_id"], live[0]);
            assert_eq!(before["delivery_uncertain"], true);
            assert_locked(db.pool()).await;
            quiet.assert_at_most_one_look();
        })
    })
    .await;
}

#[tokio::test]
async fn a_refused_post_that_overtook_the_newest_before_its_look_is_replaced_once() {
    refused_it_is_replaced_once(LOOK).await;
}

#[tokio::test]
async fn a_refused_post_that_overtook_the_newest_before_its_claim_is_replaced_once() {
    refused_it_is_replaced_once(CLAIM).await;
}

#[tokio::test]
async fn an_unclear_post_that_overtook_the_newest_before_its_look_stays_locked() {
    unclear_it_stays_locked(LOOK).await;
}

#[tokio::test]
async fn an_unclear_post_that_overtook_the_newest_before_its_claim_stays_locked() {
    unclear_it_stays_locked(CLAIM).await;
}

#[derive(Debug)]
struct WatchedLane {
    lane: PgSendAdmission,
    asked: Mutex<Vec<Instant>>,
}

impl SendAdmission for WatchedLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        self.asked.lock().expect("lane").push(Instant::now());
        self.lane.admit()
    }
}

impl WatchedLane {
    fn new(pool: &PgPool) -> Arc<Self> {
        Arc::new(Self {
            lane: PgSendAdmission::new(pool.clone(), "test-token").expect("send lane"),
            asked: Mutex::default(),
        })
    }

    fn asked_since(&self, from: Instant) -> Vec<Instant> {
        let asked = self.asked.lock().expect("lane");
        asked.iter().copied().filter(|at| *at >= from).collect()
    }
}

fn assert_short_tries(asked: &[Instant], expected: RangeInclusive<usize>) {
    let tries: Vec<_> = asked
        .chunk_by(|earlier, later| *later - *earlier < Duration::from_secs(1))
        .collect();
    assert!(expected.contains(&tries.len()), "{} tries", tries.len());
    for asked in &tries {
        let took = asked[asked.len() - 1] - asked[0];
        assert!(took < 2 * REFUSED_WAIT, "one try asked for {took:?}");
    }
    for pair in tries.windows(2) {
        let pause = pair[1][0] - pair[0][pair[0].len() - 1];
        assert!(pause >= POST_WAIT, "tried again after {pause:?}");
    }
}

async fn logged(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT outcome FROM automation_audit_log WHERE action = 'sticky.run'
          ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .expect("audit log")
}

struct NoTurn {
    runtime: Arc<CommandRuntime>,
    idle: usize,
    lane: Arc<WatchedLane>,
    last_message: u64,
}

impl NoTurn {
    async fn for_the_repost(discord: &Discord, pool: &PgPool) -> (Self, AdmissionPermit) {
        one_second_cooldown(pool).await;
        let lane = WatchedLane::new(pool);
        let runtime = runtime_on(discord, pool, lane.clone());
        let idle = Arc::strong_count(&runtime);
        assert_eq!(say(discord, &runtime).await.1, ActivityOutcome::Reposted);
        let (last_message, outcome) = say(discord, &runtime).await;
        assert_eq!(outcome, ActivityOutcome::Held);
        let other_call = lane.lane.admit().await.expect("the lane is free");
        let refused = async {
            while logged(pool).await.len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), refused)
            .await
            .expect("the repost asks for the lane");
        assert_eq!(logged(pool).await, ["ok", "post_failed"]);
        assert_own_nonces(discord, 1);
        let sticky = row(pool).await.expect("sticky");
        assert_eq!(sticky["delivery_uncertain"], false);
        assert_eq!(sticky["claim_token"], serde_json::Value::Null);
        let quiet = Self {
            runtime,
            idle,
            lane,
            last_message,
        };
        (quiet, other_call)
    }

    async fn ends_with(&self, discord: &Discord, posts: usize) {
        nothing_is_running(&self.runtime, self.idle).await;
        assert_own_nonces(discord, posts);
        tokio::time::sleep(2 * POST_WAIT + Duration::from_secs(1)).await;
        assert_own_nonces(discord, posts);
        assert_eq!(Arc::strong_count(&self.runtime), self.idle);
        assert_eq!(self.runtime.sticky_channels(), 0);
    }
}

#[tokio::test]
async fn a_repost_without_a_turn_is_made_once_when_the_lane_is_free() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            nothing_is_running(&quiet.runtime, quiet.idle).await;
            assert_only_sticky_is_below(&discord, quiet.last_message);
            quiet.ends_with(&discord, 2).await;
            assert_eq!(logged(db.pool()).await, ["ok", "post_failed", "ok"]);
        })
    })
    .await;
}

#[tokio::test]
async fn a_lane_that_stays_busy_is_asked_again_every_five_seconds() {
    fixture(|db| {
        Box::pin(async move {
            sqlx::raw_sql(
                "CREATE FUNCTION slow_release() RETURNS trigger AS $$
                 BEGIN PERFORM pg_sleep(0.150); RETURN NEW; END; $$ LANGUAGE plpgsql;
                 CREATE TRIGGER slow_release BEFORE UPDATE ON sticky_messages FOR EACH ROW
                 WHEN (OLD.claim_token IS NOT NULL AND NEW.claim_token IS NULL
                       AND NEW.last_message_id IS NOT DISTINCT FROM OLD.last_message_id)
                 EXECUTE FUNCTION slow_release();",
            )
            .execute(db.pool())
            .await
            .expect("slow the claim release so overlapping waits are observable");
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
            let mut members = JoinSet::new();
            let mut last_message = 0;
            for _ in 0..8 {
                last_message = discord.next_id();
                let runtime = quiet.runtime.clone();
                members.spawn(async move { message_at(&runtime, last_message).await });
            }
            while let Some(outcome) = members.join_next().await {
                assert_eq!(outcome.expect("message"), ActivityOutcome::Held);
            }

            let since = Instant::now();
            while since.elapsed() < Duration::from_secs(17) {
                assert_eq!(quiet.runtime.sticky_channels(), 1);
                let running = Arc::strong_count(&quiet.runtime) - quiet.idle;
                assert_eq!(running, 1, "one wait for all nine messages");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_short_tries(&quiet.lane.asked_since(since), 3..=4);
            assert_own_nonces(&discord, 1);
            assert_eq!(logged(db.pool()).await, ["ok", "post_failed"], "one entry");

            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            nothing_is_running(&quiet.runtime, quiet.idle).await;
            assert_only_sticky_is_below(&discord, last_message);
            quiet.ends_with(&discord, 2).await;
            assert_eq!(logged(db.pool()).await, ["ok", "post_failed", "ok"]);
        })
    })
    .await;
}

#[tokio::test]
async fn a_lane_that_gets_free_during_a_try_is_used_in_that_try() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
            let since = Instant::now();
            let refused_again = || !quiet.lane.asked_since(since).is_empty();
            super::wait_for_timeout(refused_again, "the next try", 2 * POST_WAIT).await;
            let started = Instant::now();
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            nothing_is_running(&quiet.runtime, quiet.idle).await;
            let took = started.elapsed();
            assert!(took < POST_WAIT, "the sticky needed one more try: {took:?}");
            assert_only_sticky_is_below(&discord, quiet.last_message);
            assert_own_nonces(&discord, 2);
        })
    })
    .await;
}

#[tokio::test]
async fn removing_the_sticky_or_stopping_the_bot_ends_the_wait_for_a_turn() {
    for stop in [false, true] {
        fixture(move |db| {
            Box::pin(async move {
                let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
                let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
                assert_eq!(quiet.runtime.sticky_channels(), 1);
                other_call
                    .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                    .await
                    .expect("the lane is free");
                if stop {
                    drop(quiet.runtime.dispatch_guard());
                    assert_eq!(quiet.runtime.sticky_channels(), 0);
                } else {
                    let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
                    quiet.runtime.on_interaction(&remove).await;
                    assert!(discord.live_ids().is_empty(), "the sticky is gone");
                }
                quiet.ends_with(&discord, 1).await;
            })
        })
        .await;
    }
}

async fn answered_after_the_wait_it_is_not_sent_again(answer: FirstPost, unclear: bool) {
    fixture(move |db| {
        Box::pin(async move {
            let discord = Discord::scripted(vec![FirstPost::Confirm, answer], Cleanup::Deleted);
            let discord = discord.await;
            let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            quiet.ends_with(&discord, 2).await;
            let sticky = row(db.pool()).await.expect("sticky");
            assert_eq!(sticky["delivery_uncertain"], unclear);
            assert_eq!(sticky["claim_token"].is_null(), !unclear, "{sticky}");
            if unclear {
                assert_locked(db.pool()).await;
            }
        })
    })
    .await;
}

#[tokio::test]
async fn a_repost_refused_after_the_wait_for_a_turn_is_not_sent_again() {
    answered_after_the_wait_it_is_not_sent_again(FirstPost::Rejected, false).await;
}

#[tokio::test]
async fn a_repost_rate_limited_after_the_wait_for_a_turn_is_made_after_the_limit() {
    fixture(|db| {
        Box::pin(async move {
            let script = vec![FirstPost::Confirm, FirstPost::RateLimited];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let (quiet, other_call) = NoTurn::for_the_repost(&discord, db.pool()).await;
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            quiet.ends_with(&discord, 3).await;
        })
    })
    .await;
}

#[tokio::test]
async fn a_repost_without_an_answer_after_the_wait_for_a_turn_is_not_sent_again() {
    answered_after_the_wait_it_is_not_sent_again(FirstPost::LostResponse, true).await;
}

#[tokio::test]
async fn a_repost_kept_back_by_a_global_limit_is_made_after_it() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let script = vec![FirstPost::Confirm, FirstPost::GlobalLimit];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let elsewhere = CHANNEL + 1;
            {
                let mut state = discord.state.lock().expect("state");
                state.more_channels.insert(messages_in(elsewhere));
            }
            let origin = Some(discord.origin.clone());
            let guard = Arc::new(RateLimitGuard::new(GuardConfig::default()).expect("guard"));
            let executor = ActionExecutor::with_proxy_and_guard("test-token".into(), origin, guard)
                .expect("loopback executor");
            let runtime = runtime_with(db.pool(), executor.clone());
            let idle = Arc::strong_count(&runtime);
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Reposted);
            let (last_message, outcome) = say(&discord, &runtime).await;
            assert_eq!(outcome, ActivityOutcome::Held);
            let other_call = executor
                .post_message(
                    &elsewhere.to_string(),
                    "hi",
                    Some(77),
                    two_bot_discord::LanePolicy::FailFast,
                )
                .await;
            assert!(matches!(other_call, Err(DiscordError::RateLimited)));

            nothing_is_running(&runtime, idle).await;
            assert_only_sticky_is_below(&discord, last_message);
            assert_own_nonces(&discord, 3);
            assert_eq!(logged(db.pool()).await, ["ok", "post_failed", "ok"]);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

async fn limit_ends_at(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT hold_until_ms FROM public.discord_send_admission")
        .fetch_one(pool)
        .await
        .expect("the lane has a limit")
}

async fn sleep_until_ms(at: i64) {
    let left = at - now_millis_for_test();
    tokio::time::sleep(Duration::from_millis(left.max(0) as u64)).await;
}

async fn wait_for_limit(pool: &PgPool) -> Option<i64> {
    tokio::time::timeout(POST_WAIT, async {
        loop {
            let limit = limit_ends_at(pool).await;
            if limit > now_millis_for_test() {
                return limit;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .ok()
}

#[tokio::test]
async fn a_missing_429_hold_is_reported_promptly() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Rejected, Cleanup::Deleted).await;
            let runtime = discord.production_lane_runtime(db.pool());
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Held);
            let limit = tokio::time::timeout(2 * POST_WAIT, wait_for_limit(db.pool()))
                .await
                .expect("still polling after a refusal");
            assert_eq!(limit, None);
        })
    })
    .await;
}

async fn a_message_during_a_limit(before_its_end: Duration, expected: ActivityOutcome) {
    fixture(move |db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let script = vec![FirstPost::Confirm, FirstPost::RateLimited];
            let discord = Discord::scripted(script, Cleanup::Deleted).await;
            let runtime = discord.production_lane_runtime(db.pool());
            let idle = Arc::strong_count(&runtime);
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Reposted);
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Held);
            let limit = wait_for_limit(db.pool())
                .await
                .expect("expected a 429 hold");
            assert_own_nonces(&discord, 2);

            sleep_until_ms(limit - before_its_end.as_millis() as i64).await;
            let (last_message, outcome) = say(&discord, &runtime).await;
            assert_eq!(outcome, expected);
            nothing_is_running(&runtime, idle).await;
            assert_only_sticky_is_below(&discord, last_message);
            assert_own_nonces(&discord, 3);
            let posted_at: i64 = sqlx::query_scalar(
                "SELECT (extract(epoch FROM last_posted_at) * 1000)::bigint FROM sticky_messages",
            )
            .fetch_one(db.pool())
            .await
            .expect("saved sticky");
            assert!(posted_at >= limit, "posted during the limit");
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_just_before_a_limit_is_over_gets_the_sticky_below_it() {
    a_message_during_a_limit(Duration::from_secs(1), ActivityOutcome::Reposted).await;
}

#[tokio::test]
async fn a_message_long_before_a_limit_is_over_gets_the_sticky_below_it() {
    a_message_during_a_limit(Duration::from_secs(6), ActivityOutcome::Held).await;
}

async fn age_the_lost_call(pool: &PgPool) {
    sqlx::query(
        "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
    )
    .bind(IN_FLIGHT_LEASE_MS)
    .execute(pool)
    .await
    .expect("end the lease of the lost call");
}

#[tokio::test]
async fn many_refused_channels_ask_as_seldom_as_one_and_then_post_one_after_another() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::LostResponse, Cleanup::Deleted).await;
            let lane = WatchedLane::new(db.pool());
            let runtime = runtime_on(&discord, db.pool(), lane.clone());
            let idle = Arc::strong_count(&runtime);
            let other_call = lane.lane.admit().await.expect("the lane is free");
            let mut messages = JoinSet::new();
            for channel in 30_000..30_010_u64 {
                add_a_sticky_in(&discord, db.pool(), channel).await;
                let id = discord.next_id();
                let runtime = runtime.clone();
                messages
                    .spawn(async move { (channel, id, message_in(&runtime, channel, id).await) });
            }
            let mut last = BTreeMap::new();
            while let Some(sent) = messages.join_next().await {
                let (channel, id, outcome) = sent.expect("message");
                assert_eq!(outcome, ActivityOutcome::Held);
                last.insert(channel, id);
            }

            let since = Instant::now();
            tokio::time::sleep(2 * POST_WAIT + Duration::from_millis(500)).await;
            assert_short_tries(&lane.asked_since(since), 1..=3);
            assert!(discord.posts().is_empty(), "nothing reached Discord");
            assert_eq!(runtime.sticky_channels(), 10);
            assert_eq!(Arc::strong_count(&runtime), idle + 10, "one wait each");

            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            let free = Instant::now();
            discord.entered().await;
            age_the_lost_call(db.pool()).await;
            nothing_is_running(&runtime, idle).await;
            let took = free.elapsed();
            let posted_at = discord.state.lock().expect("state").posted_at.clone();
            for pair in posted_at.windows(2) {
                let pause = pair[1] - pair[0];
                assert!(pause >= LANE_GAP, "no time for other calls: {pause:?}");
            }
            assert!(
                took < 3 * POST_WAIT,
                "all channels had a turn after {took:?}"
            );
            let unclear: Vec<String> = sqlx::query_scalar(
                "SELECT channel_id FROM sticky_messages WHERE delivery_uncertain",
            )
            .fetch_all(db.pool())
            .await
            .expect("stickies");
            assert_eq!(unclear.len(), 1, "one answer got lost: {unclear:?}");
            for (channel, last) in last {
                if channel.to_string() != unclear[0] {
                    assert_sticky_is_last_in(&discord, db.pool(), channel, last).await;
                }
            }
            tokio::time::sleep(POST_WAIT + Duration::from_secs(1)).await;
            assert_own_nonces(&discord, 10);
            let channels = discord.state.lock().expect("state").posted_in.clone();
            assert_eq!(channels.into_values().collect::<BTreeSet<_>>().len(), 10);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

async fn three_of_four_refused_channels_need_no_repost(change: &'static str, stays_busy: bool) {
    fixture(move |db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let lane = WatchedLane::new(db.pool());
            let runtime = runtime_on(&discord, db.pool(), lane.clone());
            let idle = Arc::strong_count(&runtime);
            let other_call = lane.lane.admit().await.expect("the lane is free");
            let mut messages = JoinSet::new();
            let mut last = 0;
            for channel in 30_000..30_004_u64 {
                add_a_sticky_in(&discord, db.pool(), channel).await;
                last = discord.next_id();
                let runtime = runtime.clone();
                messages.spawn(async move { message_in(&runtime, channel, last).await });
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            while let Some(outcome) = messages.join_next().await {
                assert_eq!(outcome.expect("message"), ActivityOutcome::Held);
            }
            let changed = sqlx::query(change).execute(db.pool()).await;
            assert_eq!(changed.expect("change").rows_affected(), 3);

            let since = Instant::now();
            if stays_busy {
                tokio::time::sleep(3 * POST_WAIT).await;
                assert_short_tries(&lane.asked_since(since), 2..=3);
                assert!(discord.posts().is_empty(), "nothing reached Discord");
                assert_eq!(runtime.sticky_channels(), 1, "only the last one waits");
                assert_eq!(Arc::strong_count(&runtime), idle + 1);
            }
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("the lane is free");
            let free = Instant::now();
            nothing_is_running(&runtime, idle).await;
            let took = free.elapsed();
            assert!(took < 2 * POST_WAIT, "the others cost a turn: {took:?}");
            assert_sticky_is_last_in(&discord, db.pool(), 30_003, last).await;
            assert_own_nonces(&discord, 1);
            assert_eq!(runtime.sticky_channels(), 0);
        })
    })
    .await;
}

#[tokio::test]
async fn removed_stickies_do_not_hold_up_the_last_channel() {
    let change = "DELETE FROM sticky_messages WHERE channel_id < '30003'";
    three_of_four_refused_channels_need_no_repost(change, false).await;
}

#[tokio::test]
async fn removed_stickies_leave_the_pause_after_a_refusal_as_it_is() {
    let change = "DELETE FROM sticky_messages WHERE channel_id < '30003'";
    three_of_four_refused_channels_need_no_repost(change, true).await;
}

#[tokio::test]
async fn disabled_stickies_do_not_hold_up_the_last_channel() {
    let change = "UPDATE sticky_messages SET enabled = FALSE WHERE channel_id < '30003'";
    three_of_four_refused_channels_need_no_repost(change, false).await;
}

#[tokio::test]
async fn stickies_that_another_post_has_do_not_hold_up_the_last_channel() {
    let change = "UPDATE sticky_messages SET claim_token = 'other', claimed_at = now(),
                         delivery_uncertain = TRUE
                   WHERE channel_id < '30003'";
    three_of_four_refused_channels_need_no_repost(change, false).await;
}

#[tokio::test]
async fn a_wait_finishes_its_repost_and_then_frees_the_bot() {
    fixture(|db| {
        Box::pin(async move {
            one_second_cooldown(db.pool()).await;
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone());
            assert_eq!(say(&discord, &runtime).await.1, ActivityOutcome::Reposted);
            let (last, outcome) = say(&discord, &runtime).await;
            assert_eq!(outcome, ActivityOutcome::Held);
            let bot = Arc::downgrade(&runtime);
            drop(runtime);
            assert!(bot.upgrade().is_some(), "the wait owns the bot");
            let freed = || bot.strong_count() == 0;
            super::wait_for_timeout(freed, "the bot to be freed", Duration::from_secs(10)).await;
            assert_only_sticky_is_below(&discord, last);
            assert_own_nonces(&discord, 2);
        })
    })
    .await;
}
