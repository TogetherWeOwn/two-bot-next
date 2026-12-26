use super::*;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::Mutex;

use tokio::runtime::Runtime;
use tokio::sync::watch;
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodMatch, AutomodRuntime, AutomodScope, DeliveryKey, FunnelDisposition,
    LedgerClaim, MessageDelivery, MessageDeliveryKind, MessageSubject, StoredOutcome,
    ViolationRecord, STAGING_GUILD_ID,
};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, ClaimFuture, PgSendAdmission, SendAdmission,
    SendCompletion, SendCooldown, TokenKey,
};
use two_bot_core::{AutomodConfig, AutomodFilter};
use two_bot_discord::automod::event_to_automod;
use two_bot_discord::automod_activation::{AutomodActivation, RestAutomodFacts};
use two_bot_discord::ActionExecutor;

use crate::automod_gateway::ProductionAutomod;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};

const CHANNEL: &str = "222222222222222222";
const AUTHOR_ROLE: &str = "555555555555555555";
const BOT: &str = "999999999999999999";
const BOT_ROLE: &str = "777777777777777777";
const OWNER: &str = "111111111111111111";
const BAD: &str = "100";
const RAID: std::ops::RangeInclusive<u32> = 1001..=1008;
const SLOW: std::ops::RangeInclusive<u32> = 2001..=2008;
const SLOW_ANSWER: Duration = Duration::from_millis(4_500);

fn is_one_of(ids: &std::ops::RangeInclusive<u32>, id: &str) -> bool {
    id.parse().is_ok_and(|id| ids.contains(&id))
}

/// Every event with the moment it came, and how many of them the gateway has sent.
#[derive(Clone, Default)]
struct Dispatches(
    Arc<Mutex<Vec<(String, tokio::time::Instant)>>>,
    Arc<AtomicUsize>,
);

impl Dispatches {
    fn push(&self, kind: &str, data: &Value) {
        let mut sent = self.0.lock().unwrap();
        let sequence = sent.len() + 1;
        let event = json!({"op": 0, "s": sequence, "t": kind, "d": data});
        sent.push((event.to_string(), tokio::time::Instant::now()));
    }

    fn message(&self, id: &str, content: &str) {
        self.push("MESSAGE_CREATE", &message(id, content));
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn get(&self, index: usize) -> Option<String> {
        self.0.lock().unwrap().get(index).map(|sent| sent.0.clone())
    }

    fn waits_for(&self, index: usize) -> Option<Duration> {
        self.0
            .lock()
            .unwrap()
            .get(index)
            .map(|sent| sent.1.elapsed())
    }
}

fn message(id: &str, content: &str) -> Value {
    json!({
        "id": id, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID, "type": 0,
        "content": content,
        "author": {"id": format!("444444444444444{id}"), "username": "mock", "discriminator": "0", "avatar": null, "bot": false},
        "member": {"roles": [AUTHOR_ROLE], "joined_at": null, "deaf": false, "mute": false, "flags": 0},
        "timestamp": "2026-10-02T00:00:00.000000+00:00", "edited_timestamp": null,
        "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false, "tts": false
    })
}

async fn gateway(dispatches: Dispatches) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let resume_url = url.clone();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok((_, mut ws)) = ServerBuilder::new().accept(stream).await else {
                continue;
            };
            let hello = json!({"op": 10, "d": {"heartbeat_interval": 45_000}}).to_string();
            let mut open = ws.send(Message::text(hello)).await.is_ok();
            let mut next = None;
            let mut pace = Duration::from_millis(10);
            while open {
                tokio::select! {
                    packet = ws.next() => {
                        let Some(Ok(packet)) = packet else { break };
                        let Some(text) = packet.as_text() else { continue };
                        let packet: Value = serde_json::from_str(text).unwrap();
                        match packet["op"].as_u64() {
                            Some(1) => {
                                let ack = json!({"op": 11, "d": null}).to_string();
                                open = ws.send(Message::text(ack)).await.is_ok();
                            }
                            Some(2) => {
                                next = Some(dispatches.len());
                                dispatches.push("READY", &ready(&resume_url, "automod-lane")["d"]);
                            }
                            Some(6) => {
                                next = packet["d"]["seq"].as_u64().map(|seen| seen as usize);
                                pace = Duration::from_millis(40);
                                dispatches.push("RESUMED", &json!({}));
                            }
                            _ => {}
                        }
                    }
                    // One at a time: the shard stops reading when more than 64 wait, and a
                    // RESUME brings more. A debug build on a busy machine needs longer than
                    // 10 ms for each.
                    () = tokio::time::sleep(pace), if next.is_some() => {
                        if let Some(frame) = next.and_then(|index| dispatches.get(index)) {
                            open = ws.send(Message::text(frame)).await.is_ok();
                            next = next.map(|index| index + 1);
                            dispatches.1.store(next.unwrap_or(0), Ordering::SeqCst);
                        }
                    }
                }
            }
        }
    });
    (url, task)
}

fn answer(request: &RestRequest) -> ScriptedResponse {
    let id = request.path.rsplit('/').next().unwrap_or_default();
    if request.method == "DELETE" {
        return ScriptedResponse::status(204);
    }
    let member = |role: &str| json!({"user": {"id": id, "username": "mock"}, "roles": [role]});
    let body = if request.path.ends_with("/users/@me") {
        json!({"id": BOT, "username": "bot", "bot": true})
    } else if request.path.contains("/messages/") {
        let is_bad = id == BAD || is_one_of(&RAID, id);
        message(id, if is_bad { "blocked" } else { "hello" })
    } else if !request.path.contains("/members/") {
        json!({"id": STAGING_GUILD_ID, "owner_id": OWNER, "roles": [
            {"id": STAGING_GUILD_ID, "position": 0, "permissions": "0"},
            {"id": AUTHOR_ROLE, "position": 1, "permissions": "0"},
            {"id": BOT_ROLE, "position": 5, "permissions": ((1_u64 << 40) | (1 << 13)).to_string()}
        ]})
    } else if id == BOT {
        member(BOT_ROLE)
    } else {
        member(AUTHOR_ROLE)
    };
    ScriptedResponse::json(200, body)
}

#[derive(Debug, Default)]
struct Lookups {
    /// After so many finished automod calls, a lookup of so many milliseconds has
    /// the lane before the next one.
    plan: Mutex<VecDeque<(usize, u64)>>,
    calls: AtomicUsize,
    due: AtomicBool,
    answer_ms: AtomicU64,
}

#[derive(Clone, Debug)]
struct SharedLane {
    lane: Arc<PgSendAdmission>,
    lookups: Arc<Lookups>,
    asks: Option<ActionExecutor>,
}

impl SharedLane {
    async fn wait_for_lookup(&self) {
        while self.asks.is_some() && self.lookups.due.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn given(&self, permit: AdmissionPermit) -> AdmissionPermit {
        if self.asks.is_none() {
            self.lookups.due.store(false, Ordering::SeqCst);
        }
        AdmissionPermit::new(Box::new(Given(permit, self.clone())))
    }
}

impl SendAdmission for SharedLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async {
            self.wait_for_lookup().await;
            Ok(self.given(self.lane.admit().await?))
        })
    }

    fn admit_until(&self, at: tokio::time::Instant) -> ClaimFuture<'_> {
        Box::pin(async move {
            self.wait_for_lookup().await;
            Ok(self.given(self.lane.admit_until(at).await?))
        })
    }
}

struct Given(AdmissionPermit, SharedLane);

impl SendCompletion for Given {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            let Self(permit, SharedLane { lookups, asks, .. }) = *self;
            permit.complete(cooldown).await?;
            let Some(asks) = asks else { return Ok(()) };
            let calls = lookups.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let mut plan = lookups.plan.lock().unwrap();
            if plan.front().is_some_and(|(after, _)| *after == calls) {
                let (_, answer_ms) = plan.pop_front().unwrap();
                lookups.answer_ms.store(answer_ms, Ordering::SeqCst);
                lookups.due.store(true, Ordering::SeqCst);
                tokio::spawn(async move { asks.servers().await.unwrap() });
            }
            Ok(())
        })
    }
}

struct World {
    db: TestDb,
    store: GatewaySessionStore,
    token: String,
    lookups: Arc<Lookups>,
    slow: Arc<AtomicBool>,
    answers_take: Arc<AtomicU64>,
    changed: Arc<Mutex<HashMap<String, ScriptedResponse>>>,
    rest: MockRest,
    dispatches: Dispatches,
    url: String,
    gateway: JoinHandle<()>,
}

struct Process {
    runtime: Option<Runtime>,
    runner: JoinHandle<Result<(), sqlx::Error>>,
    automod: Arc<ProductionAutomod>,
    stop: watch::Sender<bool>,
}

fn session_store(pool: &PgPool) -> GatewaySessionStore {
    GatewaySessionStore::new(pool.clone(), STAGING_GUILD_ID.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
    )
}

impl World {
    async fn new() -> Self {
        ensure_crypto_provider();
        let db = TestDb::with_pool_max(5).await;
        let dispatches = Dispatches::default();
        let (url, gateway) = gateway(dispatches.clone()).await;
        let lookups = Arc::new(Lookups::default());
        let planned = Arc::clone(&lookups);
        let changed = Arc::<Mutex<HashMap<String, ScriptedResponse>>>::default();
        let now = Arc::clone(&changed);
        let slow = Arc::new(AtomicBool::new(true));
        let is_slow = Arc::clone(&slow);
        let answers_take = Arc::<AtomicU64>::default();
        let takes = Arc::clone(&answers_take);
        let rest = MockRest::with_responder(move |request| {
            if !request.path.contains("/users/@me/guilds") {
                let read = request.path.split_once("/messages/");
                let read = read.filter(|_| request.method == "GET");
                let changed = read.and_then(|(_, id)| now.lock().unwrap().get(id).cloned());
                let answer = changed.unwrap_or_else(|| answer(request));
                let id = &request.path[request.path.len().saturating_sub(4)..];
                if is_one_of(&SLOW, id) && is_slow.load(Ordering::SeqCst) {
                    return answer.delayed(SLOW_ANSWER);
                }
                let ms = takes.load(Ordering::SeqCst);
                return answer.delayed(Duration::from_millis(ms));
            }
            let ms = planned.answer_ms.load(Ordering::SeqCst);
            ScriptedResponse::json(200, json!([{"id": STAGING_GUILD_ID}]))
                .delayed(Duration::from_millis(ms))
        });
        Self {
            store: session_store(&db.pool),
            token: format!("automod-lane-{}", db.schema.replace('_', "-")),
            lookups,
            slow,
            answers_take,
            changed,
            rest: rest.await,
            db,
            dispatches,
            url,
            gateway,
        }
    }

    async fn hold_lane(&self) -> AdmissionPermit {
        let lane = PgSendAdmission::new(self.db.pool.clone(), &self.token).unwrap();
        lane.admit().await.unwrap()
    }

    async fn start(&self) -> Process {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let options = database_guard::test_options();
        let options = options.options([("search_path", self.db.schema.clone())]);
        let (token, origin, url) = (self.token.clone(), self.rest.origin(), self.url.clone());
        let lookups = Arc::clone(&self.lookups);
        let (stop, mut stopping) = watch::channel(false);
        let start = async move {
            let pool = PgPoolOptions::new()
                .max_connections(5)
                .connect_with(options)
                .await
                .unwrap();
            let lane = Arc::new(PgSendAdmission::new(pool.clone(), &token).unwrap());
            let executor = |asks| {
                let (lane, lookups) = (Arc::clone(&lane), Arc::clone(&lookups));
                let lane = Arc::new(SharedLane {
                    lane,
                    lookups,
                    asks,
                });
                ActionExecutor::with_admission(token.clone(), Some(origin.clone()), lane).unwrap()
            };
            let executor = executor(Some(executor(None)));
            let automod = production(pool.clone(), executor);
            let started = Arc::clone(&automod);
            let shutdown = async move {
                let _ = stopping.wait_for(|stopping| *stopping).await;
            };
            let store = session_store(&pool);
            let (mut runner, state) =
                spawn_runner_with_store(&store, &url, None, Some(automod), shutdown).await;
            tokio::select! {
                () = wait_connected(&state) => {}
                ended = &mut runner => panic!("the shard ended before it was connected: {ended:?}"),
            }
            (runner, started)
        };
        let (runner, automod) = runtime.spawn(start).await.unwrap();
        Process {
            runtime: Some(runtime),
            runner,
            automod,
            stop,
        }
    }

    async fn long_lookup(&self) {
        let lookups = &self.lookups;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !lookups.plan.lock().unwrap().is_empty() || lookups.due.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the long lookup must get the lane");
    }

    async fn worker_done(&self) {
        wait_sequence(&self.store, self.dispatches.len() as u64).await;
    }

    async fn sent_and_not_saved(&self) -> usize {
        let saved = self.store.load().await.unwrap();
        let saved = saved.map_or(0, |saved| saved.sequence as usize);
        self.dispatches.1.load(Ordering::SeqCst) - saved
    }

    /// Ends only by a panic, when the worker has not saved an event `most` after it came.
    async fn each_event_is_saved_within(&self, most: Duration) {
        loop {
            let saved = self.store.load().await.unwrap();
            let saved = saved.map_or(0, |saved| saved.sequence as usize);
            let waits = self.dispatches.waits_for(saved).unwrap_or_default();
            assert!(waits < most, "event {} waits for {waits:?}", saved + 1);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_deleted(&self) {
        self.wait_for_deletes(1).await;
        assert_eq!(self.deletes(), 1, "the waiting message must be deleted");
    }

    async fn wait_for_deletes(&self, count: usize) {
        let _ = tokio::time::timeout(Duration::from_secs(20), async {
            while self.deleted().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    fn deletes(&self) -> usize {
        let deleted = self.deleted();
        assert!(deleted.iter().all(|id| id == BAD), "{deleted:?}");
        deleted.len()
    }

    fn deleted(&self) -> Vec<String> {
        let requests = self.rest.requests();
        let deletes = requests.iter().filter(|request| request.method == "DELETE");
        deletes
            .filter_map(|request| Some(request.path.rsplit_once('/')?.1.to_owned()))
            .collect()
    }

    async fn violations(&self) -> i64 {
        sqlx::query_scalar("SELECT coalesce(sum(violation_count), 0) FROM automod_violations")
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
    }

    async fn clean_stored(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(DISTINCT member_id) FROM events
             WHERE event_type = 'first_message' AND member_id NOT LIKE '%' || $1",
        )
        .bind(BAD)
        .fetch_one(&self.db.pool)
        .await
        .unwrap()
    }

    async fn replays_change_nothing(&self, process: Process) {
        self.dispatches.message(BAD, "blocked");
        self.worker_done().await;
        process.stop().await;
        let restarted = self.start().await;
        self.dispatches.message(BAD, "blocked");
        self.worker_done().await;
        restarted.stop().await;
        assert_eq!(self.deletes(), 1);
        assert_eq!(self.violations().await, 1);
    }

    async fn close(self) {
        self.gateway.abort();
        self.rest.shutdown().await;
        self.db.close().await;
    }
}

impl Process {
    async fn stop(mut self) {
        self.stop.send_replace(true);
        (&mut self.runner).await.unwrap().unwrap();
    }

    fn crash(self) {}
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_lane_delays_the_delete_but_never_stops_the_gateway() {
    let world = World::new().await;
    let process = world.start().await;
    let holder = world.hold_lane().await;
    world.dispatches.message(BAD, "blocked");
    for id in 101..=180 {
        tokio::time::sleep(Duration::from_millis(16)).await;
        world.dispatches.message(&id.to_string(), "hello");
    }
    assert_eq!(world.deletes(), 0, "the lane was busy during the burst");
    holder.complete(None).await.unwrap();
    world.worker_done().await;
    world.wait_deleted().await;
    assert!(!process.runner.is_finished(), "the shard kept running");
    assert_eq!(world.clean_stored().await, 80);
    world.replays_change_nothing(process).await;
    world.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_lookup_before_the_background_delete_loses_nothing() {
    for (hold_ms, plan) in [(0, vec![(4, 500), (7, 4_000)]), (300, vec![(4, 4_000)])] {
        let world = World::new().await;
        *world.lookups.plan.lock().unwrap() = plan.into();
        let process = world.start().await;
        let holder = match hold_ms {
            0 => None,
            _ => Some(world.hold_lane().await),
        };
        world.dispatches.message(BAD, "blocked");
        if let Some(holder) = holder {
            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
            holder.complete(None).await.unwrap();
        }
        world.long_lookup().await;
        for id in 101..=180 {
            tokio::time::sleep(Duration::from_millis(16)).await;
            world.dispatches.message(&id.to_string(), "hello");
        }
        world.worker_done().await;
        assert_eq!(world.deletes(), 0, "the worker did not wait for the lookup");
        assert_eq!(world.clean_stored().await, 80);
        world.wait_deleted().await;
        assert!(!process.runner.is_finished(), "the shard kept running");
        world.replays_change_nothing(process).await;
        world.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_changes_during_a_long_lookup_is_left_alone() {
    let mut clean = message(BAD, "hello");
    clean["edited_timestamp"] = json!("2026-10-02T00:00:05.000000+00:00");
    let ids = json!({"id": BAD, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID});
    let edited = ScriptedResponse::json(200, clean.clone());
    let deleted = ScriptedResponse::status(404);
    for (case, now, event) in [
        ("edited, no event", &edited, None),
        (
            "edited, full event",
            &edited,
            Some(("MESSAGE_UPDATE", &clean)),
        ),
        (
            "edited, partial event",
            &edited,
            Some(("MESSAGE_UPDATE", &ids)),
        ),
        ("deleted, no event", &deleted, None),
        ("deleted, event", &deleted, Some(("MESSAGE_DELETE", &ids))),
    ] {
        let world = World::new().await;
        *world.lookups.plan.lock().unwrap() = vec![(4, 500), (7, 4_000)].into();
        let process = world.start().await;
        world.dispatches.message(BAD, "blocked");
        world.long_lookup().await;
        world
            .changed
            .lock()
            .unwrap()
            .insert(BAD.to_owned(), now.clone());
        if let Some((kind, data)) = event {
            world.dispatches.push(kind, data);
        }
        world.worker_done().await;
        assert_eq!(world.deletes(), 0, "{case}: the task still waits");
        process.stop().await;
        assert_eq!(world.deletes(), 0, "{case}");
        assert_eq!(world.violations().await, 0, "{case}");
        world.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_could_not_be_read_is_deleted_without_a_restart() {
    let world = World::new().await;
    let process = world.start().await;
    let failure = ScriptedResponse::status(500);
    let changed = || world.changed.lock().unwrap();
    changed().insert(BAD.to_owned(), failure);
    world.dispatches.message(BAD, "blocked");
    for id in 101..=180 {
        world.dispatches.message(&id.to_string(), "hello");
    }
    world.worker_done().await;
    assert_eq!(world.clean_stored().await, 80);
    assert_eq!(world.deletes(), 0, "nobody knows what the message is now");
    assert_eq!(world.violations().await, 0);
    changed().clear();
    world.wait_deleted().await;
    assert!(!process.runner.is_finished(), "the shard kept running");
    world.replays_change_nothing(process).await;
    world.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_read_is_not_made_again_before_discord_allows_it() {
    let world = World::new().await;
    let process = world.start().await;
    let limited = ScriptedResponse::rate_limited(4.0, "4");
    world
        .changed
        .lock()
        .unwrap()
        .insert(BAD.to_owned(), limited);
    world.dispatches.message(BAD, "blocked");
    world.worker_done().await;
    let made = world.rest.requests().len();
    world.changed.lock().unwrap().clear();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        world.rest.requests().len(),
        made,
        "no call in the first 3 s"
    );
    world.wait_deleted().await;
    world.replays_change_nothing(process).await;
    world.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_waiting_for_the_lane_is_sent_before_a_clean_stop() {
    let world = World::new().await;
    let first = world.start().await;
    let holder = world.hold_lane().await;
    world.dispatches.message(BAD, "blocked");
    world.worker_done().await;
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(world.deletes(), 0, "the lane was busy when the stop came");
        holder.complete(None).await.unwrap();
    };
    tokio::join!(first.stop(), release);
    assert_eq!(world.deletes(), 1);
    assert_eq!(world.violations().await, 1);

    let second = world.start().await;
    world.dispatches.message(BAD, "blocked");
    world.worker_done().await;
    second.stop().await;
    assert_eq!(world.deletes(), 1);
    assert_eq!(world.violations().await, 1);
    world.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_waiting_for_the_lane_survives_a_crash() {
    let world = World::new().await;
    let first = world.start().await;
    let holder = world.hold_lane().await;
    world.dispatches.message(BAD, "blocked");
    world.worker_done().await;
    first.crash();
    assert_eq!(world.deletes(), 0);
    holder.complete(None).await.unwrap();

    let second = world.start().await;
    world.wait_deleted().await;
    assert_eq!(world.violations().await, 1);
    world.replays_change_nothing(second).await;
    world.close().await;
}

/// Discord sends more events than the gateway queue takes while matches wait. With a
/// `reason`, the shard is told to stop then and ends with that error.
async fn a_full_queue_loses_no_match(slow: usize, reason: Option<&str>) {
    let time_to_finish = async {
        let (world, process) = with_a_full_queue(slow, reason).await;
        if reason.is_none() {
            world.worker_done().await;
            assert!(!process.runner.is_finished(), "the shard kept running");
        }
        world.wait_for_deletes(RAID.count()).await;
        process.automod.finish(Duration::ZERO).await;
        world.ends_with(process, RAID.collect()).await;
    };
    let no_time = async {
        let (world, process) = with_a_full_queue(slow, reason).await;
        process.automod.finish(Duration::ZERO).await;
        let done = world.deleted();
        assert!(done.len() < 6, "{done:?}: too few matches still wait");
        let left = world.clean_up_two();
        tokio::time::sleep(SLOW_ANSWER).await;
        process.crash();
        let next = world.start().await;
        world.wait_for_deletes(left.len()).await;
        world.ends_with(next, left).await;
    };
    tokio::join!(time_to_finish, no_time);
}

async fn with_a_full_queue(slow: usize, reason: Option<&str>) -> (World, Process) {
    let world = World::new().await;
    let mut process = world.start().await;
    let holder = world.hold_lane().await;
    for id in RAID {
        world.dispatches.message(&id.to_string(), "blocked");
    }
    world.worker_done().await;
    assert!(world.deleted().is_empty(), "the lane was busy");
    let paused = times_reading_paused();
    for id in SLOW.take(slow) {
        let mut message = message(&id.to_string(), "hello");
        message.as_object_mut().unwrap().remove("member");
        world.dispatches.push("MESSAGE_CREATE", &message);
    }
    holder.complete(None).await.unwrap();
    for id in 101..=180 {
        world.dispatches.message(&id.to_string(), "hello");
    }
    if slow == 1 {
        // The slow lookup has the lane now. After it the task makes one delete a second, so
        // that matches still wait when a slow machine has filled the queue.
        tokio::time::sleep(Duration::from_secs(1)).await;
        world.answers_take.store(200, Ordering::SeqCst);
    }
    // Other tests in this process can raise the count too. One event is with the worker,
    // 64 fill the queue, and the next one does not fit.
    let full = async {
        while times_reading_paused() == paused || world.sent_and_not_saved().await < 66 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let full = tokio::time::timeout(Duration::from_secs(20), full).await;
    full.expect("the queue must be full");
    if let Some(reason) = reason {
        process.stop.send_replace(true);
        let stop = tokio::time::timeout(Duration::from_secs(60), &mut process.runner);
        let error = stop.await.unwrap().unwrap().unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
    let sequence = world.store.load().await.unwrap().unwrap().sequence;
    let saved = sequence > RAID.count() as u64;
    assert!(saved, "Discord does not send the matches again");
    world.slow.store(false, Ordering::SeqCst);
    world.answers_take.store(0, Ordering::SeqCst);
    (world, process)
}

fn times_reading_paused() -> u64 {
    rsvp::global_series("two_bot_gateway_dispatch_waits_total ")
}

impl World {
    /// One message of the raid is edited clean and one is removed. Returns the others.
    fn clean_up_two(&self) -> Vec<u32> {
        let (edited, removed) = (1007, 1008);
        let mut clean = message(&edited.to_string(), "hello");
        clean["edited_timestamp"] = json!("2026-10-02T00:00:05.000000+00:00");
        self.changed.lock().unwrap().extend([
            (edited.to_string(), ScriptedResponse::json(200, clean)),
            (removed.to_string(), ScriptedResponse::status(404)),
        ]);
        RAID.filter(|id| ![edited, removed].contains(id)).collect()
    }

    async fn ends_with(self, process: Process, bad: Vec<u32>) {
        let totals = async || {
            let mut deleted = self.deleted();
            deleted.sort();
            (deleted, self.violations().await)
        };
        let expected: Vec<_> = bad.iter().map(u32::to_string).collect();
        let expected = (expected, bad.len() as i64);
        assert_eq!(totals().await, expected);
        process.crash();
        let next = self.start().await;
        for id in RAID {
            self.dispatches.message(&id.to_string(), "blocked");
        }
        self.worker_done().await;
        next.stop().await;
        assert_eq!(totals().await, expected, "after a replay");
        self.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_in_reading_loses_no_waiting_match() {
    a_full_queue_loses_no_match(1, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_that_takes_too_long_loses_no_waiting_match() {
    // Eight slow answers take 36 s, and the drain may take 30 s.
    a_full_queue_loses_no_match(8, Some("dispatch drain deadline exceeded")).await;
}

/// Eight bad messages among 72 clean ones, one every 100 ms, and Discord needs 2 s for each
/// answer. An event may wait for one call, but not for the four or five that one bad message
/// needs. A slow test machine still saves the clean ones faster than they come.
async fn after_a_raid_on_a_slow_discord() -> (World, Process) {
    let world = World::new().await;
    let mut process = world.start().await;
    world.answers_take.store(2_000, Ordering::SeqCst);
    let raid = async {
        for (bad, clean) in RAID.zip((101..).step_by(9)) {
            world.dispatches.message(&bad.to_string(), "blocked");
            for id in clean..clean + 9 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                world.dispatches.message(&id.to_string(), "hello");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        world.worker_done().await;
    };
    tokio::select! {
        () = raid => {}
        () = world.each_event_is_saved_within(Duration::from_secs(5)) => {}
        ended = &mut process.runner => panic!("the shard stopped: {ended:?}"),
    }
    let deleted = world.deleted().len();
    assert!(deleted < 4, "the worker waited for {deleted} deletes");
    (world, process)
}

/// The worker leaves a stored match to the background task when the call ends in which the next
/// event came. Without a next event it goes on for 1.5 s, which is two of these calls.
#[tokio::test(flavor = "multi_thread")]
async fn an_event_waits_for_only_one_call_of_the_message_before_it() {
    let world = World::new().await;
    let process = world.start().await;
    world.answers_take.store(1_400, Ordering::SeqCst);
    world.dispatches.message(BAD, "blocked");
    world.dispatches.message("101", "hello");
    let sent = tokio::time::Instant::now();
    world.worker_done().await;
    let waited = sent.elapsed();
    assert!(waited < Duration::from_millis(2_100), "{waited:?}");
    world.answers_take.store(0, Ordering::SeqCst);
    world.wait_for_deletes(1).await;
    process.stop().await;
    assert_eq!(world.deleted(), [BAD]);
    world.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raid_on_a_slow_discord_never_stops_the_shard() {
    let (world, process) = after_a_raid_on_a_slow_discord().await;
    world.answers_take.store(0, Ordering::SeqCst);
    world.wait_for_deletes(RAID.count()).await;
    assert!(!process.runner.is_finished(), "the shard kept running");
    world.ends_with(process, RAID.collect()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_during_a_raid_loses_no_match_that_left_the_worker() {
    let (world, process) = after_a_raid_on_a_slow_discord().await;
    // A crash during a call would leave the lane taken for its 60 s lease.
    world.answers_take.store(300, Ordering::SeqCst);
    let lane = PgSendAdmission::new(world.db.pool.clone(), &world.token).unwrap();
    let holder = loop {
        match lane.admit().await {
            Ok(holder) => break holder,
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    };
    process.crash();
    holder.complete(None).await.unwrap();
    world.answers_take.store(0, Ordering::SeqCst);
    let before = world.deleted().len();
    assert!(before < RAID.count(), "nothing was left at the crash");
    let next = world.start().await;
    world.wait_for_deletes(RAID.count()).await;
    world.ends_with(next, RAID.collect()).await;
}

/// Discord can send an edit without its author, so that nothing can be stored before the bot
/// has read the message. Here edits come while matches wait, and then the process dies.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_an_edit_without_author_data_loses_nothing() {
    let world = World::new().await;
    let first = world.start().await;
    let holder = world.hold_lane().await;
    for id in RAID {
        world.dispatches.message(&id.to_string(), "blocked");
    }
    world.worker_done().await;
    world.answers_take.store(300, Ordering::SeqCst);
    holder.complete(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let edit = json!({"id": BAD, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID});
    world.dispatches.push("MESSAGE_UPDATE", &edit);
    world.worker_done().await;
    let before = world.deleted().len();
    assert!(before < 4, "{before}: matches still wait at the crash");
    // A crash during a call would leave the lane taken for its 60 s lease.
    let lane = PgSendAdmission::new(world.db.pool.clone(), &world.token).unwrap();
    let holder = loop {
        match lane.admit().await {
            Ok(holder) => break holder,
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    };
    first.crash();
    holder.complete(None).await.unwrap();
    world.answers_take.store(0, Ordering::SeqCst);
    let next = world.start().await;
    world.wait_for_deletes(RAID.count() + 1).await;
    let bad = std::iter::once(100).chain(RAID).collect();
    world.ends_with(next, bad).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_that_comes_again_after_a_clean_up_is_left_alone() {
    let world = World::new().await;
    let first = world.start().await;
    world.dispatches.message("101", "hello");
    world.worker_done().await;
    first.crash();
    for id in RAID {
        world.dispatches.message(&id.to_string(), "blocked");
    }
    let left = world.clean_up_two();
    let next = world.start().await;
    world.worker_done().await;
    next.automod.finish(Duration::from_secs(20)).await;
    world.ends_with(next, left).await;
}

#[derive(Debug)]
struct MemoryLane(TokenKey, Arc<AtomicBool>);

struct Released;

impl SendCompletion for Released {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for MemoryLane {
    fn token_key(&self) -> &TokenKey {
        &self.0
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let busy = self.1.load(Ordering::SeqCst);
        Box::pin(async move {
            if busy {
                return Err(AdmissionError::Blocked);
            }
            Ok(AdmissionPermit::new(Box::new(Released)))
        })
    }
}

#[derive(Default)]
struct OpenLedger(Mutex<Option<AutomodMatch>>);

impl AutomodClaimLedger for OpenLedger {
    type Claim = ();
    type Error = String;

    async fn ledger_claim(&self, key: &DeliveryKey) -> Result<LedgerClaim<()>, String> {
        let stored = self.0.lock().unwrap().clone();
        let stored = stored.filter(|matched| matched.subject.message_id == key.message_id);
        Ok(stored.map_or(LedgerClaim::Acquired(()), |matched| {
            LedgerClaim::Preserved((), matched)
        }))
    }
    async fn ledger_preserve(&self, _: &(), matched: &AutomodMatch) -> Result<bool, String> {
        *self.0.lock().unwrap() = Some(matched.clone());
        Ok(true)
    }
    async fn ledger_mark_started(&self, _: &()) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_complete(&self, _: &(), _: &StoredOutcome) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_release(&self, _: &()) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_record(
        &self,
        _: &(),
        _: &MessageSubject,
        _: AutomodFilter,
        _: &str,
    ) -> Result<ViolationRecord, String> {
        Ok(ViolationRecord {
            count: 1,
            inserted: true,
        })
    }
}

fn enforcing() -> HashMap<String, String> {
    HashMap::from(
        [
            ("TWO_AUTOMOD", "1"),
            ("TWO_AUTOMOD_ENFORCE", "1"),
            ("TWO_AUTOMOD_BAD_WORDS", "blocked"),
            ("TWO_OWEN_USER_ID", OWNER),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    )
}

fn production(pool: PgPool, executor: ActionExecutor) -> Arc<ProductionAutomod> {
    let guild = STAGING_GUILD_ID.parse().unwrap();
    let resolved = crate::automod_gateway::resolve(&enforcing(), guild).unwrap();
    crate::automod_gateway::build(resolved.unwrap(), pool, executor)
}

fn memory_executor(rest: &MockRest, busy: &Arc<AtomicBool>) -> ActionExecutor {
    ensure_crypto_provider();
    let token = "automod-memory-lane";
    let lane = MemoryLane(TokenKey::for_bot_token(token).unwrap(), busy.clone());
    ActionExecutor::with_admission(token.to_owned(), Some(rest.origin()), Arc::new(lane)).unwrap()
}

fn delivery(message: Value) -> MessageDelivery {
    let create = serde_json::from_value(message).unwrap();
    let event = twilight_model::gateway::event::Event::MessageCreate(Box::new(create));
    event_to_automod(&event, 1_790_726_400_000).unwrap()
}

#[tokio::test]
async fn a_clean_create_without_member_data_keeps_xp_and_text_automations() {
    use crate::automod_gateway::{process, runs_text_automations};

    let rest = MockRest::with_responder(answer).await;
    let busy = Arc::new(AtomicBool::new(true));
    let executor = memory_executor(&rest, &busy);
    let facts = RestAutomodFacts::new(executor.clone(), OWNER.into(), Default::default());
    let scope = AutomodScope {
        guild_id: STAGING_GUILD_ID.to_owned(),
        live_approved: false,
    };
    let runtime = AutomodRuntime::new(AutomodConfig::from_map(&enforcing()).unwrap(), scope);
    let automod = AutomodActivation::new(runtime, OpenLedger::default(), facts, executor);
    let at = "2026-10-02T00:00:00.000Z";
    let bad = process(&automod, delivery(message(BAD, "blocked")), at).await;
    assert_eq!(bad.funnel, FunnelDisposition::CaptureOnly);

    busy.store(false, Ordering::SeqCst);
    let mut clean = message("101", "hello");
    clean.as_object_mut().unwrap().remove("member");
    let clean = process(&automod, delivery(clean), at).await;
    let deletes = |rest: &MockRest| {
        let requests = rest.requests();
        requests.iter().filter(|r| r.method == "DELETE").count()
    };
    assert_eq!(deletes(&rest), 0, "the earlier delivery is not finished");
    assert_eq!(clean.funnel, FunnelDisposition::Accept, "XP");
    assert!(runs_text_automations(Some(clean.trigger)));
    automod.finish(Duration::from_secs(5)).await;
    assert_eq!(deletes(&rest), 1);
    rest.shutdown().await;
}

fn has_its_own_process(test: &str, environment: HashMap<String, String>) -> bool {
    const CHILD: &str = "TWO_TEST_AUTOMOD_SETTINGS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let module = module_path!().split_once("::").unwrap().1;
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .envs(environment)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_match_of_an_earlier_process_follows_the_stored_settings() {
    let test = "a_match_of_an_earlier_process_follows_the_stored_settings";
    if !has_its_own_process(test, enforcing()) {
        return;
    }
    let world = World::new().await;
    let settings = two_bot_cutover::settings::SettingsStore::new(&world.db.pool);
    let first = world.start().await;
    let holder = world.hold_lane().await;
    world.dispatches.message(BAD, "blocked");
    world.worker_done().await;
    first.crash();
    holder.complete(None).await.unwrap();
    let database = std::env::var("TWO_GATEWAY_TEST_DATABASE_URL").unwrap();
    let mut database = url::Url::parse(&database).unwrap();
    database
        .query_pairs_mut()
        .append_pair("options[search_path]", &world.db.schema);
    let poll = crate::settings_jobs::job(database.as_str());

    let enforce = "TWO_AUTOMOD_ENFORCE";
    let off = Some(json!(false));
    let stored = settings.set(STAGING_GUILD_ID, enforce, off, "operator");
    stored.await.unwrap();
    let requests = world.rest.requests().len();
    let second = world.start().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    (poll.action)().await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(world.rest.requests().len(), requests, "it asked Discord");
    second.stop().await;
    assert_eq!(world.violations().await, 0);

    let on = settings.set(STAGING_GUILD_ID, enforce, None, "operator");
    on.await.unwrap();
    (poll.action)().await.unwrap();
    let third = world.start().await;
    world.wait_deleted().await;
    world.replays_change_nothing(third).await;
    world.close().await;
}

#[tokio::test]
async fn a_waiting_delivery_brings_the_published_settings() {
    let test = "a_waiting_delivery_brings_the_published_settings";
    let mut dry_run = enforcing();
    dry_run.insert("TWO_AUTOMOD_ENFORCE".into(), "0".into());
    if !has_its_own_process(test, dry_run) {
        return;
    }
    let database = "postgres://127.0.0.1:9/none";
    let _poll = crate::settings_jobs::job(database);
    let pool = PgPoolOptions::new().connect_lazy(database).unwrap();
    let rest = MockRest::with_responder(answer).await;
    let executor = memory_executor(&rest, &Arc::new(AtomicBool::new(true)));
    let automod = production(pool, executor);
    assert!(!automod.preview(AutomodRuntime::dry_run), "it enforces");

    let mut edit = delivery(message(BAD, "blocked"));
    (edit.kind, edit.snapshot) = (MessageDeliveryKind::Update, None);
    let _ = automod.process(edit, "2026-10-02T00:00:00.000Z").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !automod.preview(AutomodRuntime::dry_run) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the environment of this process says dry-run");
    automod.finish(Duration::ZERO).await;
    rest.shutdown().await;
}
