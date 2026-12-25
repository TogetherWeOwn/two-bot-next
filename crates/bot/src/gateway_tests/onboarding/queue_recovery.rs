//! Queued onboarding across a full queue, a busy send lane, an erasure, a cut
//! send and a rejoin: the real shard, queue and store against a mock Discord
//! that knows who is in the server and since when.

use std::ops::Range;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    Mutex,
};

use two_bot_core::backup::guild_config::{STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID};
use two_bot_core::onboarding::TWO_GUILD_ID;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey, IN_FLIGHT_LEASE_MS,
};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::{opt_back_in, opt_out_member};
use two_bot_cutover::CutoverDb;
use two_bot_testsupport::TestDatabase;

use super::*;

mod deletion;
mod departures;
mod erasure;
mod gaps;
mod held_slot;
mod late_choice;
mod lost_session;
mod restart;
mod round_trips;
mod safety;
mod stays;
mod two_leaves;

const MEMBER: u64 = 300_000_000_000_000_000;
const JOINED_AT: i64 = RECEIPT_AT;
const REJOINED_AT: i64 = JOINED_AT + 60_000;
const QUEUE_LIMIT: u64 = 32;
const WELCOMES: &str = "/api/v10/channels/12/messages";
const GOODBYES: &str = "/api/v10/channels/13/messages";
/// May ban.
const MODERATOR_ROLE: &str = "500000000000000077";
/// May delete messages and time members out.
const BOT_ROLE: &str = "500000000000000088";

/// The server that the bot serves. `TWO_DEPLOY_ENV` names its role, as it does for
/// the bot. Without a role it is some other server.
fn server() -> u64 {
    let id = match std::env::var("TWO_DEPLOY_ENV").as_deref() {
        Ok("production") => TWO_GUILD_ID,
        Ok("staging") => TWO_STAGING_GUILD_ID,
        Ok(role) => panic!("no server has the role {role}"),
        Err(_) => "200000000000000022",
    };
    id.parse().unwrap()
}

/// Who Discord says is here and since when, and how it answers a message.
#[derive(Default)]
struct World {
    here: HashMap<u64, i64>,
    roles: HashMap<u64, &'static str>,
    messages: HashMap<String, Value>,
    read_delay: Duration,
    post_delay: Duration,
    refuse_posts: bool,
    hide_join_times: bool,
}

fn answer(world: &World, request: &RestRequest) -> ScriptedResponse {
    let path = request.path.strip_prefix("/api/v10").unwrap();
    if path.ends_with("/callback") {
        return ScriptedResponse::status(204);
    }
    if request.method == "PATCH" && path.contains("/members/") {
        return ScriptedResponse::json(200, json!({}));
    }
    if request.method == "PATCH" {
        assert!(path.ends_with("/messages/@original"), "{path}");
        return ScriptedResponse::json(200, json!({"id":"98"}));
    }
    if request.method == "DELETE" {
        return ScriptedResponse::status(204);
    }
    if request.method == "POST" {
        return if world.refuse_posts {
            ScriptedResponse::rate_limited(0.1, "1")
        } else {
            ScriptedResponse::json(201, json!({"id":"99"}))
        }
        .delayed(world.post_delay);
    }
    if path == "/users/@me" {
        return ScriptedResponse::json(200, json!({"id":"999","bot":true,"username":"bot"}));
    }
    if path == "/applications/@me" {
        return ScriptedResponse::json(200, json!({"id":STAGING_BOT_APPLICATION_ID}));
    }
    if let Some((_, id)) = path.split_once("/messages/") {
        return ScriptedResponse::json(200, world.messages[id].clone());
    }
    if let Some(id) = path.strip_prefix("/channels/") {
        return ScriptedResponse::json(
            200,
            json!({"id":id,"guild_id":server().to_string(),"type":0,"permission_overwrites":[]}),
        );
    }
    let guild = path
        .strip_prefix(&format!("/guilds/{}", server()))
        .expect("only this server is read");
    let role = |id: &str, permissions: &str, position: u8| json!({"id":id,"permissions":permissions,"position":position,"managed":false});
    let roles = json!([
        role(&server().to_string(), "3072", 0),
        role(MODERATOR_ROLE, "4", 1),
        role(BOT_ROLE, "1099511635968", 2)
    ]);
    match guild {
        "" => ScriptedResponse::json(
            200,
            json!({"id":server().to_string(),"owner_id":"888","roles":roles}),
        ),
        "/roles" => ScriptedResponse::json(200, roles),
        "/members/999" => ScriptedResponse::json(
            200,
            json!({"user":{"id":"999","bot":true},"roles":[BOT_ROLE]}),
        ),
        _ => {
            let id = guild.strip_prefix("/members/").unwrap();
            match world.here.get(&id.parse().unwrap()) {
                Some(joined_at) => {
                    let joined_at = (!world.hide_join_times).then(|| joined_at_wire(*joined_at));
                    let roles = Vec::from_iter(world.roles.get(&id.parse().unwrap()));
                    ScriptedResponse::json(
                        200,
                        json!({"user":{"id":id,"bot":false},"roles":roles,"pending":false,
                            "joined_at":joined_at}),
                    )
                }
                None => {
                    ScriptedResponse::json(404, json!({"code":10007,"message":"Unknown Member"}))
                }
            }
            .delayed(world.read_delay)
        }
    }
}

fn welcome(member: u64) -> OnboardingJob {
    OnboardingJob::Welcome {
        guild_id: server(),
        member_id: member,
        bot: false,
        pending: false,
        trigger: MembershipTrigger::Joined { pending: false },
        roles: vec![],
    }
}

fn join(seq: u64, member: u64, joined_at: i64) -> Value {
    json!({"op":0,"s":seq,"t":"GUILD_MEMBER_ADD","d":{
        "guild_id":server().to_string(),
        "user":{"id":member.to_string(),"username":"mock-member","discriminator":"0","bot":false},
        "roles":[],"deaf":false,"mute":false,"flags":0,"pending":false,
        "joined_at":joined_at_wire(joined_at)
    }})
}

fn left(seq: u64, member: u64) -> Value {
    json!({"op":0,"s":seq,"t":"GUILD_MEMBER_REMOVE","d":{
        "guild_id":server().to_string(),
        "user":{"id":member.to_string(),"username":"mock-member","discriminator":"0"}
    }})
}

fn goodbye(member: u64) -> OnboardingJob {
    OnboardingJob::Goodbye {
        guild_id: server(),
        username: "mock-member".into(),
        bot: false,
        joined_at_ms: Some(JOINED_AT),
        member_id: Some(member),
    }
}

/// What the gateway records about a join or leave beside the job.
fn fact(event_type: EventType, member: u64, at: i64) -> FunnelEvent {
    FunnelEvent {
        guild_id: server(),
        member_id: Some(member),
        occurred_at: two_bot_core::funnel::format_iso_millis(at),
        ..event(event_type, "")
    }
}

struct Bench {
    db: TestDatabase,
    mock: MockRest,
    world: Arc<Mutex<World>>,
}

impl Bench {
    /// A saved session at sequence 1, so every start resumes it.
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("guarded disposable database");
        let world = Arc::new(Mutex::new(World::default()));
        let seen = world.clone();
        let mock =
            MockRest::with_responder(move |request| answer(&seen.lock().unwrap(), request)).await;
        let bench = Self { db, mock, world };
        bench.store_dispatch(1, vec![], None).await;
        bench
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn store(&self) -> GatewaySessionStore {
        GatewaySessionStore::new(self.db.pool().clone(), server().to_string(), 0)
            .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
                Some("ws://127.0.0.1:1"),
            ))
    }

    async fn store_dispatch(&self, seq: u64, events: Vec<FunnelEvent>, job: Option<GatewayJob>) {
        let facts = FunnelBatch {
            events,
            ..Default::default()
        };
        self.store_facts(seq, facts, job).await;
    }

    /// A join with a time that Discord gave, whose welcome is done. The bot misses
    /// nothing after it, so the stay is proven.
    async fn store_welcomed_join(&self, seq: u64, member: u64, joined_at: i64) {
        self.store_join(seq, member, joined_at, joined_at).await;
        sqlx::query(
            "UPDATE gateway_onboarding_jobs SET state = 'completed', payload = NULL
             WHERE seq = $1",
        )
        .bind(seq as i64)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    async fn store_facts(&self, seq: u64, facts: FunnelBatch, job: Option<GatewayJob>) {
        self.store()
            .commit_dispatch_with_job(&checkpoint(SESSION, seq, "ws://127.0.0.1:1"), facts, job)
            .await
            .unwrap();
    }

    /// A proven join with its welcome.
    async fn store_join(&self, seq: u64, member: u64, joined_at: i64, received_at: i64) {
        let job = GatewayJob {
            payload: welcome(member).durable_payload().unwrap(),
            occurred_at_ms: received_at,
        };
        let join = fact(EventType::MemberJoin, member, joined_at);
        let facts = FunnelBatch {
            discord_join: Some((member, join.occurred_at.clone())),
            events: vec![join],
            ..Default::default()
        };
        self.store_facts(seq, facts, Some(job)).await;
    }

    async fn store_leave(&self, seq: u64, member: u64, received_at: i64) {
        let job = GatewayJob {
            payload: goodbye(member).durable_payload().unwrap(),
            occurred_at_ms: received_at,
        };
        self.store_dispatch(
            seq,
            vec![fact(EventType::MemberLeave, member, received_at)],
            Some(job),
        )
        .await;
    }

    fn runtime(&self, executor: ActionExecutor) -> OnboardingRuntime {
        ensure_crypto_provider();
        let vars = [
            ("DISCORD_GUILD_ID", server().to_string()),
            ("TWO_ONBOARDING_MODE", "session".into()),
            ("TWO_ONBOARDING_DRY_RUN", "0".into()),
            ("DISCORD_LANDING_CHANNEL_IDS", "12".into()),
            ("DISCORD_GOODBYE_CHANNEL_IDS", "13".into()),
            ("DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID", "10".into()),
            ("DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID", "11".into()),
        ]
        .map(|(key, value)| (key.to_owned(), value));
        OnboardingRuntime::new(
            self.db.pool().clone(),
            executor,
            &HashMap::from(vars),
            server(),
            999,
        )
        .unwrap()
    }

    /// One process: resume the saved session on a fresh socket.
    async fn start(&self) -> (GatewayFixture, Runner) {
        let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(self.mock.origin())).unwrap();
        self.start_with(self.runtime(executor)).await
    }

    async fn start_with(&self, runtime: OnboardingRuntime) -> (GatewayFixture, Runner) {
        let mut ws = gateway(true).await;
        sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
            .bind(&ws.mock.url)
            .execute(self.db.pool())
            .await
            .unwrap();
        let store = self.store();
        let saved = load_boot_session(&store).await.unwrap();
        let shard = transport::test_shard(saved.as_ref(), &ws.mock.url, None).unwrap();
        let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));
        let state = Arc::new(RwLock::new(GatewayState::Armed));
        let task = tokio::spawn(run_shard(
            shard,
            pipeline.clone(),
            state.clone(),
            store,
            None,
            Some(Arc::new(runtime)),
            None,
            None,
            None,
            std::future::pending(),
        ));
        let auth = ws.mock.authentication().await;
        assert_eq!(auth["op"], 6);
        assert_eq!(auth["d"]["seq"], self.sequence().await);
        let runner = Runner {
            task,
            pipeline,
            state,
        };
        (ws, runner)
    }

    async fn erase(&self, member: u64) {
        erase_member(
            self.db.pool(),
            &server().to_string(),
            &member.to_string(),
            ErasureMode::Execute {
                actor: "queue-recovery-test",
            },
        )
        .await
        .unwrap();
    }

    async fn sequence(&self) -> u64 {
        self.store().load().await.unwrap().unwrap().sequence
    }

    async fn open_jobs(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM gateway_onboarding_jobs
             WHERE state IN ('pending', 'running', 'failed')",
        )
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    /// The member opts out and in again. That deletes what the bot recorded
    /// about them, and leaves the queue.
    async fn opt_out_and_back_in(&self, member: u64) {
        let db = CutoverDb::from_pool(self.db.pool().clone());
        let (guild, member) = (server().to_string(), member.to_string());
        opt_out_member(&db, &guild, &member, "queue-recovery-test")
            .await
            .unwrap();
        assert!(opt_back_in(&db, &guild, &member).await.unwrap());
    }

    /// The state and attempts of one job once no worker owns it any more.
    async fn settled(&self, seq: u64) -> (String, i32) {
        loop {
            let row: Option<(String, i32)> = sqlx::query_as(
                "SELECT state, attempts FROM gateway_onboarding_jobs WHERE seq = $1",
            )
            .bind(seq as i64)
            .fetch_optional(self.db.pool())
            .await
            .unwrap();
            match row {
                Some(row) if row.0 != "pending" && row.0 != "running" => return row,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    /// As [`Self::settled`], but only for a job of the session on record. A new
    /// session counts from the start again, so an earlier one has the same numbers.
    async fn settled_now(&self, seq: u64) -> (String, i32) {
        loop {
            let settled: Option<(String, i32)> = sqlx::query_as(
                "SELECT job.state, job.attempts FROM gateway_onboarding_jobs job
                 JOIN gateway_sessions now USING (guild_id, shard_id, session_id)
                 WHERE job.seq = $1 AND job.state NOT IN ('pending', 'running')",
            )
            .bind(seq as i64)
            .fetch_optional(self.db.pool())
            .await
            .unwrap();
            match settled {
                Some(settled) => return settled,
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    fn goodbyes(&self) -> usize {
        posts(&self.mock)
            .iter()
            .filter(|post| post.path == GOODBYES)
            .count()
    }

    /// Every member a welcome request named, in the order Discord got them.
    fn welcomed(&self) -> Vec<u64> {
        posts(&self.mock)
            .iter()
            .filter(|post| post.path == WELCOMES)
            .map(|post| {
                let body: Value = serde_json::from_slice(&post.body).unwrap();
                let named = &body["allowed_mentions"]["users"][0];
                named.as_str().unwrap().parse().unwrap()
            })
            .collect()
    }

    async fn recorded(&self, event_type: &str) -> Vec<u64> {
        let members: Vec<String> = sqlx::query_scalar(
            "SELECT member_id FROM events WHERE event_type = $1 ORDER BY member_id",
        )
        .bind(event_type)
        .fetch_all(self.db.pool())
        .await
        .unwrap();
        members.iter().map(|id| id.parse().unwrap()).collect()
    }

    async fn finish(self, result: std::thread::Result<()>) {
        self.mock.shutdown().await;
        self.db.close().await.expect("drop the owned database");
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }
}

async fn failure(mut runner: Runner) -> String {
    (&mut runner.task)
        .await
        .expect("shard must not panic")
        .expect_err("this start must fail closed")
        .to_string()
}

/// 32 welcomes are open and Discord sends one more event. The refused event
/// must stay with Discord, and the start must still work the queue down: a
/// start that leaves it full can only be refused again.
async fn full_queue_accepts_the_replayed_event(leaves: bool) {
    let bench = Bench::new().await;
    // Five paced reads for each of 32 welcomes take about 18 seconds.
    let result = bounded_by(Duration::from_secs(60), async {
        for n in 0..QUEUE_LIMIT {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        let next = QUEUE_LIMIT + 2;
        let (kind, member, refused) = if leaves {
            let member = MEMBER + QUEUE_LIMIT - 1;
            bench.world().here.remove(&member);
            ("member_leave", member, left(next, member))
        } else {
            let member = MEMBER + QUEUE_LIMIT;
            bench.world().here.insert(member, JOINED_AT);
            ("member_join", member, join(next, member, JOINED_AT))
        };

        let (ws, runner) = bench.start().await;
        ws.send(refused.clone()).await;
        let reason = failure(runner).await;
        assert!(reason.contains("queue capacity exceeded"), "{reason}");
        assert_eq!(
            bench.sequence().await,
            next - 1,
            "nothing refused is acknowledged"
        );
        assert!(!bench.recorded(kind).await.contains(&member));
        assert_eq!(
            bench.open_jobs().await,
            0,
            "accepted jobs make room before the exit"
        );
        drop(ws);

        let (ws, runner) = bench.start().await;
        ws.send(refused).await;
        ws.send(resumed(next + 1)).await;
        assert_eq!(bench.settled(next).await, ("completed".into(), 1));
        assert!(!runner.task.is_finished());
        runner.stop().await;

        let mut here: Vec<u64> = bench.world().here.keys().copied().collect();
        here.sort_unstable();
        let mut welcomed = bench.welcomed();
        welcomed.sort_unstable();
        assert_eq!(welcomed, here, "one welcome for everybody who is here");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, here);
        let mut recorded = bench.recorded(kind).await;
        recorded.retain(|id| *id == member);
        assert_eq!(recorded, [member]);
        assert_eq!(bench.goodbyes(), usize::from(leaves));
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_full_queue_accepts_the_replayed_join() {
    full_queue_accepts_the_replayed_event(false).await;
}

#[tokio::test]
async fn onboarding_queue_full_queue_accepts_the_replayed_leave() {
    full_queue_accepts_the_replayed_event(true).await;
}

/// The backlog is longer than one drain. The start must end in time, and not in
/// the middle of a message: nobody could tell whether that one arrived.
#[tokio::test]
async fn onboarding_queue_drain_that_runs_out_of_time_cuts_no_message() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        for n in 0..QUEUE_LIMIT {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        bench.world().post_delay = Duration::from_secs(4);
        let next = QUEUE_LIMIT + 2;
        let (ws, runner) = bench.start().await;
        ws.send(join(next, MEMBER + QUEUE_LIMIT, JOINED_AT)).await;
        let began = std::time::Instant::now();
        let reason = failure(runner).await;
        assert!(reason.contains("queue capacity exceeded"), "{reason}");
        assert!(began.elapsed() < Duration::from_secs(35));
        drop(ws);

        let cut: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM gateway_onboarding_jobs WHERE state = 'running'",
        )
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(cut, 0, "the last claimed job had time to end");
        let sent = bench.welcomed();
        assert!(!sent.is_empty());
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, sent);
        assert_eq!(
            bench.open_jobs().await,
            QUEUE_LIMIT as i64 - sent.len() as i64
        );
    })
    .await;
    bench.finish(result).await;
}

/// A welcome is ready to leave when the drain has seconds left, fewer than it
/// may take. The cut would hide whether it arrived, so a later start sends it.
/// Waiting is not failing: however often it happens, the attempts stay.
async fn late_message_waits_for_a_later_start(starts: u64, lane_free_at: u64, row_free_at: u64) {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(120), async {
        for n in 0..QUEUE_LIMIT {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        sqlx::query("UPDATE gateway_onboarding_jobs SET attempts = 1 WHERE seq = 2")
            .execute(bench.db.pool())
            .await
            .unwrap();
        bench.world().post_delay = Duration::from_secs(4);
        let next = QUEUE_LIMIT + 2;
        for start in 1..=starts {
            let (runtime, lane) = shared_lane(&bench, 0..0);
            lane.held.store(true, Ordering::SeqCst);
            let (ws, runner) = bench.start_with(runtime).await;
            ws.send(join(next, MEMBER + QUEUE_LIMIT, JOINED_AT)).await;
            let began = tokio::time::Instant::now();
            tokio::time::sleep_until(began + Duration::from_secs(5)).await;
            let mut row = bench.db.pool().begin().await.unwrap();
            sqlx::query("SELECT FROM gateway_onboarding_jobs WHERE seq = 2 FOR UPDATE")
                .execute(&mut *row)
                .await
                .unwrap();
            tokio::time::sleep_until(began + Duration::from_secs(lane_free_at)).await;
            lane.held.store(false, Ordering::SeqCst);
            tokio::time::sleep_until(began + Duration::from_secs(row_free_at)).await;
            row.commit().await.unwrap();
            let reason = failure(runner).await;
            assert!(
                reason.contains("queue capacity exceeded"),
                "start {start}: {reason}"
            );
            assert!(bench.welcomed().is_empty(), "too late to see it through");
            assert_eq!(bench.open_jobs().await, QUEUE_LIMIT as i64);
            drop(ws);
        }

        bench.world().post_delay = Duration::ZERO;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(next)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 2));
        assert_eq!(bench.welcomed()[0], MEMBER, "the next start sends it");
        assert!(bench
            .recorded(EVENT_ONBOARDING_PROMPTED)
            .await
            .contains(&MEMBER));
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_drain_starts_no_message_that_it_may_have_to_cut() {
    late_message_waits_for_a_later_start(3, 24, 24).await;
}

/// The database holds up the write that has to come before the message.
#[tokio::test]
async fn onboarding_queue_drain_starts_no_message_after_a_slow_mark() {
    late_message_waits_for_a_later_start(1, 21, 25).await;
}

/// The token-wide send lane. Another request (a member list read, the other
/// onboarding job) has it while `held`, or when the attempts in `busy` come by.
#[derive(Debug)]
struct SharedLane {
    key: TokenKey,
    attempts: AtomicUsize,
    busy: Range<usize>,
    held: AtomicBool,
    /// The attempt that waits for `resume`, once it said so with `reached`.
    pause_at: usize,
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

struct Released;

impl SendCompletion for Released {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for SharedLane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        let busy = self.held.load(Ordering::SeqCst) || self.busy.contains(&attempt);
        Box::pin(async move {
            if attempt == self.pause_at {
                self.reached.notify_one();
                self.resume.notified().await;
            }
            if busy {
                Err(AdmissionError::Blocked)
            } else {
                Ok(AdmissionPermit::new(Box::new(Released)))
            }
        })
    }
}

fn shared_lane(bench: &Bench, busy: Range<usize>) -> (OnboardingRuntime, Arc<SharedLane>) {
    lane_with(bench, busy, usize::MAX)
}

fn lane_with(
    bench: &Bench,
    busy: Range<usize>,
    pause_at: usize,
) -> (OnboardingRuntime, Arc<SharedLane>) {
    let lane = Arc::new(SharedLane {
        key: TokenKey::for_bot_token(TOKEN).unwrap(),
        attempts: AtomicUsize::new(0),
        busy,
        held: AtomicBool::new(false),
        pause_at,
        reached: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    ensure_crypto_provider();
    let executor =
        ActionExecutor::with_admission(TOKEN.into(), Some(bench.mock.origin()), lane.clone())
            .unwrap();
    (bench.runtime(executor), lane)
}

/// Guild, roles, bot member, channel, recipient, message.
const WELCOME_REQUESTS: usize = 6;
/// More refusals in a row than one request may fail.
const BUSY_ATTEMPTS: usize = 10;

#[tokio::test]
async fn onboarding_queue_welcome_waits_when_any_of_its_requests_meets_a_busy_lane() {
    let bench = Bench::new().await;
    let result = bounded(async {
        for held in 0..WELCOME_REQUESTS {
            let member = MEMBER + held as u64;
            bench.world().here.insert(member, JOINED_AT);
            let (runtime, lane) = shared_lane(&bench, held..held + BUSY_ATTEMPTS);
            let outcome = runtime.handle(welcome(member), RECEIPT_AT).await;
            assert!(
                outcome.is_ok(),
                "request {held} met a busy lane: {outcome:?}"
            );
            assert!(lane.attempts.load(Ordering::SeqCst) >= WELCOME_REQUESTS + BUSY_ATTEMPTS);
        }
        let members: Vec<u64> = (0..WELCOME_REQUESTS as u64).map(|n| MEMBER + n).collect();
        assert_eq!(bench.welcomed(), members);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, members);
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_wait_for_a_lane_that_never_frees_is_bounded() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(90), async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        let began = std::time::Instant::now();
        let wait_from = |request| {
            let (runtime, _) = shared_lane(&bench, request..usize::MAX);
            async move { runtime.handle(welcome(MEMBER), RECEIPT_AT).await }
        };
        let (read, message) = tokio::join!(wait_from(0), wait_from(WELCOME_REQUESTS - 1));
        assert!(
            read.is_err() && message.is_err(),
            "the job stays queued for the next start"
        );
        let lease = Duration::from_millis(IN_FLIGHT_LEASE_MS.unsigned_abs());
        assert!(began.elapsed() > lease, "a held lane is free by then");
        assert!(
            began.elapsed() < Duration::from_secs(65),
            "a read waits no longer than a message"
        );
        assert!(bench.welcomed().is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
    })
    .await;
    bench.finish(result).await;
}

/// The erasure commits while the welcome is still queued, or after a worker
/// took it and before it is sent. The other member shows the queue goes on.
async fn erased_member_is_left_alone(running: bool) {
    let bench = Bench::new().await;
    let result = bounded(async {
        for n in 0..2 {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        if !running {
            bench.erase(MEMBER).await;
        }
        bench.world().read_delay = Duration::from_secs(1);
        let (_ws, runner) = if running {
            let (ws, runner) = bench.start().await;
            ws.send(resumed(4)).await;
            // The next event would end this start, because of the erasure.
            restart::saved(&bench, 4).await;
            (ws, runner)
        } else {
            lost_session::start_after(&bench, &[]).await
        };
        if running {
            let recipient = format!("/api/v10/guilds/{}/members/{MEMBER}", server());
            wait_request(&bench.mock, "GET", &recipient).await;
            bench.erase(MEMBER).await;
        }
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));
        while bench.open_jobs().await != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            bench.welcomed(),
            [MEMBER + 1],
            "nothing is sent after the erasure"
        );
        assert_eq!(
            bench.recorded(EVENT_ONBOARDING_PROMPTED).await,
            [MEMBER + 1]
        );
        let kept: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM gateway_onboarding_jobs WHERE seq = 2 OR payload LIKE $1",
        )
        .bind(format!("%{MEMBER}%"))
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(kept, 0, "the queue keeps nothing about the erased member");
        assert!(!runner.task.is_finished(), "an erased job is not a failure");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_erasure_removes_a_pending_welcome() {
    erased_member_is_left_alone(false).await;
}

#[tokio::test]
async fn onboarding_queue_erasure_stops_a_welcome_that_is_not_sent_yet() {
    erased_member_is_left_alone(true).await;
}

/// Discord got the welcome and no answer came back: the process ended, or the
/// request timed out. Nobody can tell whether it was posted, so no later start
/// and no other event of that stay may send it again, and a last attempt that
/// ends this way may not block it. A real rejoin is welcomed as usual.
async fn uncertain_welcome_is_closed(killed: bool, earlier_attempts: i32) {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        sqlx::query("UPDATE gateway_onboarding_jobs SET attempts = $1")
            .bind(earlier_attempts)
            .execute(bench.db.pool())
            .await
            .unwrap();
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.world().here.insert(MEMBER + 1, JOINED_AT);
        bench.world().post_delay = Duration::from_secs(30);
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        wait_request(&bench.mock, "POST", WELCOMES).await;
        if killed {
            runner.stop().await;
        } else {
            let reason = failure(runner).await;
            assert!(
                reason.contains("onboarding worker failed (discord)"),
                "{reason}"
            );
        }
        drop(ws);

        bench.world().post_delay = Duration::ZERO;
        let (ws, runner) = bench.start().await;
        ws.send(join(4, MEMBER + 1, JOINED_AT)).await;
        ws.send(join(5, MEMBER, JOINED_AT)).await;
        for seq in 4..=5 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(
            bench.welcomed(),
            [MEMBER, MEMBER + 1],
            "the first welcome is not repeated"
        );
        let attempts = earlier_attempts + 1;
        assert_eq!(bench.settled(2).await, ("interrupted".into(), attempts));
        assert_eq!(
            bench.recorded(EVENT_ONBOARDING_PROMPTED).await,
            [MEMBER, MEMBER + 1]
        );

        bench.world().here.remove(&MEMBER);
        ws.send(left(6, MEMBER)).await;
        assert_eq!(bench.settled(6).await, ("completed".into(), 1));
        bench.world().here.insert(MEMBER, REJOINED_AT);
        ws.send(join(7, MEMBER, REJOINED_AT)).await;
        ws.send(join(8, MEMBER, REJOINED_AT)).await;
        for seq in 7..=8 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [MEMBER, MEMBER + 1, MEMBER]);
        assert_eq!(bench.goodbyes(), 1);
        assert!(!runner.task.is_finished());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_welcome_cut_by_the_end_of_the_process_is_not_sent_again() {
    uncertain_welcome_is_closed(true, 0).await;
}

#[tokio::test]
async fn onboarding_queue_welcome_that_timed_out_is_not_sent_again() {
    uncertain_welcome_is_closed(false, 2).await;
}

#[tokio::test]
async fn onboarding_queue_refused_welcome_is_sent_by_the_next_start() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.world().refuse_posts = true;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (discord)"),
            "{reason}"
        );
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        drop(ws);

        bench.world().refuse_posts = false;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 2));
        assert_eq!(
            bench.welcomed(),
            [MEMBER, MEMBER],
            "a 429 proves nothing was posted"
        );
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Failures still count. The third one keeps the job for an operator.
#[tokio::test]
async fn onboarding_queue_third_failure_stops_the_queue() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.world().refuse_posts = true;
        for start in 0..3 {
            let (ws, runner) = bench.start().await;
            ws.send(resumed(start + 3)).await;
            let reason = failure(runner).await;
            assert!(
                reason.contains("onboarding worker failed (discord)"),
                "{reason}"
            );
        }
        bench.world().refuse_posts = false;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(6)).await;
        failure(runner).await;
        assert_eq!(bench.settled(2).await, ("failed".into(), 3));
        assert_eq!(bench.welcomed(), [MEMBER; 3], "no fourth attempt");
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_welcome_of_an_ended_stay_is_not_sent_into_the_next_one() {
    let bench = Bench::new().await;
    let result = bounded(async {
        // The member already left and came back. The bot hears it in order.
        bench.world().here.insert(MEMBER, REJOINED_AT);
        let (ws, runner) = bench.start().await;
        ws.send(join(2, MEMBER, JOINED_AT)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        ws.send(left(3, MEMBER)).await;
        ws.send(join(4, MEMBER, REJOINED_AT)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [MEMBER], "one stay, one welcome");
        assert_eq!(bench.goodbyes(), 0, "they are back");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        assert_eq!(bench.recorded("member_join").await, [MEMBER, MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_works_one_member_in_order() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.world().post_delay = Duration::from_secs(1);
        let (ws, runner) = bench.start().await;
        ws.send(join(2, MEMBER, JOINED_AT)).await;
        wait_request(&bench.mock, "POST", WELCOMES).await;
        // They leave and come back while the first welcome is still in flight.
        bench.world().here.insert(MEMBER, REJOINED_AT);
        ws.send(left(3, MEMBER)).await;
        ws.send(join(4, MEMBER, REJOINED_AT)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        assert_eq!(
            bench.welcomed(),
            [MEMBER, MEMBER],
            "each stay gets its welcome"
        );
        assert_eq!(bench.goodbyes(), 0, "they are back");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
