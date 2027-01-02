//! Automod claims whose process dies before it finishes: real workers, a real
//! database and a mock Discord that remembers what it was told to delete.

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::{atomic::AtomicUsize, Mutex};

use two_bot_core::automod_runtime::{CompletionKind, MessageDelivery, STAGING_GUILD_ID};
use two_bot_core::gateway_session::ResumePolicy;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionPermit, ClaimFuture, PgSendAdmission, SendAdmission, TokenKey,
};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_discord::automod::{partial_edit_delivery, PartialEdit};
use two_bot_discord::automod_activation::{Activation, ActivationOutcome};
use two_bot_discord::ActionExecutor;
use two_bot_testsupport::{guard_database_url, TestDatabase};

use super::*;
use crate::automod_gateway::{self, ProductionAutomod};
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};

const CHANNEL: &str = "222222222222222222";
const MESSAGE: &str = "666666666666666666";
const OTHER_MESSAGES: [&str; 2] = ["666666666666666664", "666666666666666665"];
const AUTHOR: &str = "444444444444444444";
const BOT: &str = "999999999999999999";
const BOT_ROLE: &str = "777777777777777777";
const STAFF_ROLE: &str = "555555555555555555";
const BYPASS_ROLE: &str = "888888888888888888";
const OWNER: &str = "111111111111111111";
const AT: &str = "2026-10-02T00:00:00.000Z";
const EDITED_AT: &str = "2026-10-02T00:01:00.000000+00:00";

const CRASH_WORKER: &str = "TWO_AUTOMOD_CRASH_WORKER";
const DECIDES: &str = "OLD.matched_filter IS NULL AND NEW.matched_filter IS NOT NULL";
const STARTS: &str = "NEW.mutation_started AND NOT OLD.mutation_started";
const SETTLES: &str = "NEW.result_json IS NOT NULL";

/// The message and its author as Discord knows them now.
struct World {
    message: Option<Value>,
    author_roles: Vec<&'static str>,
    readable: bool,
    guild_readable: bool,
    grant_on_guild_read: Option<&'static str>,
    /// Take this request, but answer it only after the delay.
    held: Option<(String, Duration)>,
}

fn message(content: &str) -> Value {
    json!({
        "id": MESSAGE, "guild_id": STAGING_GUILD_ID, "channel_id": CHANNEL, "type": 0,
        "author": {"id": AUTHOR, "username": "fixture", "discriminator": "0", "bot": false},
        "member": {"roles": [], "joined_at": null, "deaf": false, "mute": false, "flags": 0},
        "content": content, "timestamp": "2026-10-02T00:00:00.000000+00:00",
        "edited_timestamp": null, "tts": false, "mention_everyone": false, "mentions": [],
        "mention_roles": [], "attachments": [], "embeds": [], "pinned": false
    })
}

fn edit(world: &mut World, content: &str) {
    let mut edited = message(content);
    edited["edited_timestamp"] = json!(EDITED_AT);
    world.message = Some(edited);
}

fn answer(world: &mut World, request: &RestRequest) -> ScriptedResponse {
    let call = format!(
        "{} {}",
        request.method,
        request.path.strip_prefix("/api/v10").unwrap()
    );
    let missing = |code| ScriptedResponse::json(404, json!({"code": code, "message": "Unknown"}));
    let guild = format!("GET /guilds/{STAGING_GUILD_ID}");
    let path = format!("/channels/{CHANNEL}/messages/{MESSAGE}");
    let response = if call == format!("DELETE {path}") {
        match world.message.take() {
            Some(_) => ScriptedResponse::status(204),
            None => missing(10008),
        }
    } else if OTHER_MESSAGES
        .iter()
        .any(|id| call == format!("DELETE /channels/{CHANNEL}/messages/{id}"))
    {
        ScriptedResponse::status(204)
    } else if call == format!("PATCH /guilds/{STAGING_GUILD_ID}/members/{AUTHOR}") {
        ScriptedResponse::json(200, json!({"user": {"id": AUTHOR}}))
    } else if call == format!("GET {path}") {
        match &world.message {
            _ if !world.readable => {
                ScriptedResponse::json(403, json!({"code": 50001, "message": "Missing Access"}))
            }
            Some(message) => ScriptedResponse::json(200, message.clone()),
            None => missing(10008),
        }
    } else if call == guild {
        if !world.guild_readable {
            return ScriptedResponse::json(
                403,
                json!({"code": 50001, "message": "Missing Access"}),
            );
        }
        if let Some(role) = world.grant_on_guild_read.take() {
            world.author_roles.push(role);
        }
        let role = |id, position, permissions: &str| json!({"id": id, "position": position, "permissions": permissions});
        ScriptedResponse::json(
            200,
            json!({"id": STAGING_GUILD_ID, "owner_id": OWNER, "roles": [
                role(STAGING_GUILD_ID, 0, "0"), role(BYPASS_ROLE, 1, "0"),
                role(STAFF_ROLE, 2, "0"), role(BOT_ROLE, 5, "1099511635968"),
            ]}),
        )
    } else if call == "GET /users/@me" {
        ScriptedResponse::json(200, json!({"id": BOT, "username": "bot", "bot": true}))
    } else if call == format!("{guild}/members/{BOT}") {
        ScriptedResponse::json(200, json!({"user": {"id": BOT}, "roles": [BOT_ROLE]}))
    } else if call == format!("{guild}/members/{AUTHOR}") {
        ScriptedResponse::json(
            200,
            json!({"user": {"id": AUTHOR}, "roles": world.author_roles}),
        )
    } else {
        panic!("unexpected request: {call}")
    };
    match world.held.take_if(|(held, _)| *held == call) {
        Some((_, delay)) => response.delayed(delay),
        None => response,
    }
}

fn delete_call() -> String {
    format!("DELETE /channels/{CHANNEL}/messages/{MESSAGE}")
}

/// One server: its database and Discord. Any number of workers can share it.
struct Bench {
    db: TestDatabase,
    world: Arc<Mutex<World>>,
    rest: MockRest,
}

impl Bench {
    async fn new(content: &str) -> Self {
        ensure_crypto_provider();
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
        let world = Arc::new(Mutex::new(World {
            message: Some(message(content)),
            author_roles: vec![],
            readable: true,
            guild_readable: true,
            grant_on_guild_read: None,
            held: None,
        }));
        let state = Arc::clone(&world);
        let rest =
            MockRest::with_responder(move |request| answer(&mut state.lock().unwrap(), request))
                .await;
        Self { db, world, rest }
    }

    fn change(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.world.lock().unwrap());
    }

    fn deletes(&self) -> usize {
        let requests = self.rest.requests();
        requests.iter().filter(|r| r.method == "DELETE").count()
    }

    async fn requested(&self, call: &str) {
        let (method, path) = call.split_once(' ').unwrap();
        eventually(call, async || {
            let requests = self.rest.requests();
            requests
                .iter()
                .any(|r| r.method == method && r.path.ends_with(path))
        })
        .await;
    }

    async fn violations(&self) -> i32 {
        sqlx::query_scalar(
            "SELECT COALESCE(sum(violation_count), 0)::int FROM automod_violations WHERE user_id = $1",
        )
        .bind(AUTHOR)
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    /// What the latest claim settled with, if it did.
    async fn settled(&self) -> Option<CompletionKind> {
        let result: Option<Value> = sqlx::query_scalar(
            "SELECT result_json FROM automod_delivery_claims ORDER BY claimed_at DESC LIMIT 1",
        )
        .fetch_one(self.db.pool())
        .await
        .unwrap();
        result.map(|result| serde_json::from_value(result["outcome"].clone()).unwrap())
    }

    /// Runs `action` in the session that is about to write `when` to a claim.
    async fn crash_point(&self, when: &str, action: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION automod_crash_point() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM {action}; RETURN NEW; END $$;
             CREATE TRIGGER automod_crash_point BEFORE UPDATE ON automod_delivery_claims
             FOR EACH ROW WHEN ({when}) EXECUTE FUNCTION automod_crash_point();"
        )))
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    async fn clear_crash_point(&self) {
        sqlx::query("DROP FUNCTION IF EXISTS automod_crash_point() CASCADE")
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    /// One more worker, with connections of its own.
    async fn worker(&self) -> Arc<ProductionAutomod> {
        automod(
            self.db.independent_pool().await.unwrap(),
            &self.rest.origin(),
        )
    }

    /// A worker loses its database session at the claim write `when`, and is gone.
    async fn abandon(&self, delivery: MessageDelivery, when: &str) {
        self.crash_point(when, "pg_terminate_backend(pg_backend_pid())")
            .await;
        let lost = self.worker().await.process(delivery, AT).await;
        assert!(
            matches!(lost.outcome, ActivationOutcome::Retained(_)),
            "{lost:?}"
        );
        self.clear_crash_point().await;
        assert_eq!(self.settled().await, None);
    }

    async fn close(self) {
        self.rest.shutdown().await;
        self.db.close().await.unwrap();
    }
}

fn automod(pool: PgPool, rest: &str) -> Arc<ProductionAutomod> {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(rest.to_owned())).unwrap();
    automod_with(pool, executor)
}

type Claimed = Result<AdmissionPermit, AdmissionError>;

/// The send lane that the whole bot shares, and how often it refused a call through this.
#[derive(Debug)]
struct SendLane {
    lane: PgSendAdmission,
    refused: AtomicUsize,
}

impl SendLane {
    fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            lane: PgSendAdmission::new(pool, TOKEN).unwrap(),
            refused: AtomicUsize::new(0),
        })
    }

    fn seen(&self, claimed: Claimed) -> Claimed {
        if matches!(claimed, Err(AdmissionError::Blocked)) {
            self.refused.fetch_add(1, Ordering::SeqCst);
        }
        claimed
    }
}

impl SendAdmission for SendLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> ClaimFuture<'_> {
        Box::pin(async { self.seen(self.lane.admit().await) })
    }

    fn admit_until(&self, at: tokio::time::Instant) -> ClaimFuture<'_> {
        Box::pin(async move { self.seen(self.lane.admit_until(at).await) })
    }
}

fn automod_with(pool: PgPool, executor: ActionExecutor) -> Arc<ProductionAutomod> {
    let vars = [
        ("TWO_AUTOMOD", "1"),
        ("TWO_AUTOMOD_ENFORCE", "1"),
        ("TWO_AUTOMOD_BAD_WORDS", "blocked"),
        ("TWO_AUTOMOD_BYPASS_ROLE_IDS", BYPASS_ROLE),
        ("TWO_OWEN_USER_ID", OWNER),
        ("TWO_MODERATION_PROTECTED_ROLE_IDS", STAFF_ROLE),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    let resolved =
        automod_gateway::resolve(&HashMap::from(vars), STAGING_GUILD_ID.parse().unwrap())
            .unwrap()
            .unwrap();
    automod_gateway::build(resolved, pool, executor)
}

fn created(content: &str) -> MessageDelivery {
    let frame = json!({"op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": message(content)}).to_string();
    let event = twilight_gateway::parse(frame, twilight_gateway::EventTypeFlags::all())
        .unwrap()
        .unwrap();
    two_bot_discord::automod::event_to_automod(&event.into(), 1_790_726_400_000).unwrap()
}

async fn two_more(worker: &ProductionAutomod, content: &str) {
    for id in OTHER_MESSAGES {
        let mut delivery = created(content);
        delivery.message_id = id.into();
        delivery.snapshot.as_mut().unwrap().message_id = id.into();
        worker.process(delivery, AT).await;
    }
}

fn edited() -> MessageDelivery {
    let edit = json!({"id": MESSAGE, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID,
        "edited_timestamp": EDITED_AT});
    partial_edit_delivery(
        &PartialEdit::from_dispatch(&edit).unwrap(),
        1_790_726_460_000,
    )
}

async fn eventually(what: &str, mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

fn session_store(pool: &PgPool) -> GatewaySessionStore {
    GatewaySessionStore::new(pool.clone(), STAGING_GUILD_ID.into(), 0)
        .with_resume_policy(ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")))
}

async fn run_bot(pool: PgPool, gateway: &str, rest: &str) -> JoinHandle<Result<(), sqlx::Error>> {
    run_with(&pool, gateway, automod(pool.clone(), rest)).await
}

async fn run_with(
    pool: &PgPool,
    gateway: &str,
    automod: Arc<ProductionAutomod>,
) -> JoinHandle<Result<(), sqlx::Error>> {
    let forever = std::future::pending();
    spawn_runner_with_store(&session_store(pool), gateway, None, Some(automod), forever)
        .await
        .0
}

/// One start of the bot whose automod shares the send lane of `bench`, as in production.
async fn run_on_the_lane(
    bench: &Bench,
    gateway: &str,
) -> (JoinHandle<Result<(), sqlx::Error>>, Arc<SendLane>) {
    let pool = bench.db.independent_pool().await.unwrap();
    let (rest, lane) = (Some(bench.rest.origin()), SendLane::new(pool.clone()));
    let executor = ActionExecutor::with_admission(TOKEN.into(), rest, lane.clone()).unwrap();
    let automod = automod_with(pool.clone(), executor);
    (run_with(&pool, gateway, automod).await, lane)
}

/// Another Discord call has the lane when automod wants it, and for `long` after that.
async fn run_while_another_call_has_the_lane(
    bench: &Bench,
    gateway: &str,
    long: Duration,
) -> JoinHandle<Result<(), sqlx::Error>> {
    let other_call = SendLane::new(bench.db.pool().clone()).admit().await;
    let (bot, lane) = run_on_the_lane(bench, gateway).await;
    eventually("the lane refuses automod", async || {
        lane.refused.load(Ordering::SeqCst) > 0
    })
    .await;
    tokio::time::sleep(long).await;
    let sent = bench.rest.requests();
    assert!(sent.is_empty(), "the other call is not over: {sent:?}");
    other_call
        .unwrap()
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    bot
}

/// Sends the message as sequence 2 to every connection: once after READY, and
/// again to whoever resumes, as Discord does until a checkpoint covers it.
async fn gateway(content: &str) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("ws://127.0.0.1:{port}");
    let ready = ready(&url, "automod-session").to_string();
    let create = json!({"op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": message(content)}).to_string();
    let resumed = json!({"op": 0, "s": 3, "t": "RESUMED", "d": {}}).to_string();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (ready, create, resumed) = (ready.clone(), create.clone(), resumed.clone());
            connections.spawn(async move {
                let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
                let hello = r#"{"op":10,"d":{"heartbeat_interval":45000}}"#;
                let _ = ws.send(Message::text(hello.to_owned())).await;
                while let Some(Ok(packet)) = ws.next().await {
                    let Some(text) = packet.as_text() else {
                        continue;
                    };
                    let packet: Value = serde_json::from_str(text).unwrap();
                    let frames = match packet["op"].as_u64() {
                        Some(1) => vec![r#"{"op":11,"d":null}"#.to_owned()],
                        Some(2) => vec![ready.clone(), create.clone()],
                        Some(6) => vec![create.clone(), resumed.clone()],
                        _ => vec![],
                    };
                    for frame in frames {
                        let _ = ws.send(Message::text(frame)).await;
                    }
                }
            });
        }
    });
    (url, task)
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum Dies {
    /// In the claim write that matches this condition, which then never commits.
    Before(&'static str),
    /// After Discord took this request and before its answer.
    During(String),
}

struct Crash {
    name: &'static str,
    content: &'static str,
    dies: Dies,
    erased: bool,
    deletes: usize,
    violations: i32,
    settled: Option<CompletionKind>,
}

/// SIGKILL the bot at each point of a claim, start it again on the same
/// database, and let Discord replay the message.
#[tokio::test]
async fn restart_finishes_what_a_killed_process_left() {
    if let Ok(worker) = std::env::var(CRASH_WORKER) {
        let [database, gateway, rest]: [String; 3] = serde_json::from_str(&worker).unwrap();
        guard_database_url(&database).unwrap();
        let options = two_bot_core::database_tls::connect_options(
            &database,
            two_bot_core::database_tls::TlsPolicy::LocalOnly,
        )
        .unwrap();
        let pool = PgPoolOptions::new()
            .connect_with(options.application_name(CRASH_WORKER))
            .await
            .unwrap();
        let ended = run_bot(pool, &gateway, &rest).await.await;
        panic!("the parent kills this worker first: {ended:?}");
    }
    let crash = |name, dies, deletes, settled| Crash {
        name,
        content: "blocked",
        dies,
        erased: false,
        deletes,
        violations: 1,
        settled,
    };
    let deleted = Some(CompletionKind::Deleted);
    let guild_read = format!("GET /guilds/{STAGING_GUILD_ID}");
    let crashes = [
        crash("claimed", Dies::Before(DECIDES), 1, deleted),
        crash("matched", Dies::During(guild_read), 1, deleted),
        crash("counted", Dies::Before(STARTS), 1, deleted),
        // Discord has the delete from here on, so nobody may send it again.
        crash("delete sent", Dies::During(delete_call()), 1, None),
        crash("delete confirmed", Dies::Before(SETTLES), 1, None),
        Crash {
            content: "clean",
            violations: 0,
            ..crash(
                "clean",
                Dies::Before(SETTLES),
                0,
                Some(CompletionKind::Accepted),
            )
        },
        Crash {
            erased: true,
            violations: 0,
            ..crash("claimed, then erased", Dies::Before(DECIDES), 1, None)
        },
    ];
    let mut wrong = Vec::new();
    for crash in crashes {
        let bench = Bench::new(crash.content).await;
        let (gateway, server) = gateway(crash.content).await;
        match &crash.dies {
            Dies::Before(when) => bench.crash_point(when, "pg_sleep(60)").await,
            Dies::During(call) => {
                bench.change(|world| world.held = Some((call.clone(), Duration::from_secs(60))));
            }
        }
        let url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
        let database = format!("{}/{}", url.rsplit_once('/').unwrap().0, bench.db.name());
        let mut worker = Process(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("gateway_tests::automod_recovery::restart_finishes_what_a_killed_process_left")
                .env(
                    CRASH_WORKER,
                    json!([database, gateway, bench.rest.origin()]).to_string(),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let sessions = async |doing: &str| -> Vec<i32> {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1 AND {doing}"
            )))
            .bind(CRASH_WORKER)
            .fetch_all(bench.db.pool())
            .await
            .unwrap()
        };
        match &crash.dies {
            Dies::Before(_) => {
                eventually("the crash point", async || {
                    !sessions("wait_event = 'PgSleep'").await.is_empty()
                })
                .await;
            }
            Dies::During(call) => bench.requested(call).await,
        }
        worker.0.kill().unwrap();
        worker.0.wait().unwrap();
        // The server does not notice a dead client inside a statement. End that
        // statement, so that it does not commit. The other sessions end by themselves.
        for pid in sessions("wait_event = 'PgSleep'").await {
            sqlx::query("SELECT pg_terminate_backend($1)")
                .bind(pid)
                .execute(bench.db.pool())
                .await
                .unwrap();
        }
        eventually("the killed worker's sessions end", async || {
            sessions("true").await.is_empty()
        })
        .await;
        bench.clear_crash_point().await;
        assert_eq!(bench.settled().await, None, "{}", crash.name);
        let store = session_store(bench.db.pool());
        assert_eq!(store.load().await.unwrap().unwrap().sequence, 1);
        if crash.erased {
            let actor = "automod-recovery-test";
            let execute = ErasureMode::Execute { actor };
            erase_member(bench.db.pool(), STAGING_GUILD_ID, AUTHOR, execute)
                .await
                .unwrap();
        }

        let restarted = run_bot(
            bench.db.independent_pool().await.unwrap(),
            &gateway,
            &bench.rest.origin(),
        )
        .await;
        wait_sequence(&store, 3).await;
        restarted.abort();
        let _ = restarted.await;
        server.abort();

        let named: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM automod_processed_messages WHERE user_id = $1)
                  + (SELECT count(*) FROM automod_delivery_claims WHERE matched_author_id = $1)",
        )
        .bind(AUTHOR)
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert!(!crash.erased || named == 0, "an erased member is stored");
        let expected = (crash.deletes, crash.violations, crash.settled);
        let found = (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await,
        );
        let report = format!(
            "{:<22} deletes, count, claim: {found:?}, want {expected:?}",
            crash.name
        );
        eprintln!("{report}");
        if found != expected {
            wrong.push(report);
        }
        bench.close().await;
    }
    assert!(wrong.is_empty(), "wrong after a restart: {wrong:?}");
}

/// During a deploy both processes run and both get the message.
#[tokio::test]
async fn second_live_worker_leaves_an_active_claim_alone() {
    let bench = Bench::new("blocked").await;
    let (gateway, server) = gateway("blocked").await;
    let guild_read = format!("GET /guilds/{STAGING_GUILD_ID}");
    bench.change(|world| world.held = Some((guild_read.clone(), Duration::from_secs(4))));
    let origin = bench.rest.origin();
    let first = run_bot(
        bench.db.independent_pool().await.unwrap(),
        &gateway,
        &origin,
    )
    .await;
    bench.requested(&guild_read).await;

    let second = run_bot(
        bench.db.independent_pool().await.unwrap(),
        &gateway,
        &origin,
    )
    .await;
    wait_sequence(&session_store(bench.db.pool()), 3).await;
    assert_eq!(
        (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await
        ),
        (0, 0, None),
        "the second worker is past the message, and the first still owns it"
    );
    eventually("the first worker settles", async || {
        bench.settled().await.is_some()
    })
    .await;
    assert_eq!(
        (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await
        ),
        (1, 1, Some(CompletionKind::Deleted))
    );
    for task in [first, second] {
        task.abort();
        let _ = task.await;
    }
    server.abort();
    bench.close().await;
}

#[tokio::test]
async fn one_of_many_restarted_workers_takes_an_abandoned_claim() {
    for when in [DECIDES, STARTS] {
        let bench = Bench::new("blocked").await;
        bench.abandon(created("blocked"), when).await;
        let mut workers = Vec::new();
        for _ in 0..8 {
            workers.push(bench.worker().await);
        }
        let results = futures_util::future::join_all(
            workers.iter().map(|w| w.process(created("blocked"), AT)),
        )
        .await;
        let finished = |result: &&Activation| matches!(&result.outcome, ActivationOutcome::Completed(receipt) if receipt.deleted);
        assert_eq!(
            results.iter().filter(finished).count(),
            1,
            "{when}: {results:?}"
        );
        let refused =
            |result: &&Activation| matches!(result.outcome, ActivationOutcome::Duplicate(_));
        assert_eq!(
            results.iter().filter(refused).count(),
            7,
            "{when}: {results:?}"
        );
        assert_eq!((bench.deletes(), bench.violations().await), (1, 1));
        bench.close().await;
    }
}

struct Meanwhile {
    name: &'static str,
    change: fn(&mut World),
    deletes: usize,
    /// For a claim that died before and after it was counted.
    violations: [i32; 2],
    settled: Option<CompletionKind>,
}

/// The message, its author and the bot's access can change while no worker runs.
#[tokio::test]
async fn recovery_acts_on_what_discord_says_now() {
    let meanwhile = |name, change, deletes, violations, settled| Meanwhile {
        name,
        change,
        deletes,
        violations,
        settled,
    };
    let skipped = Some(CompletionKind::AlreadyProcessed);
    let deleted = Some(CompletionKind::Deleted);
    let changes = [
        meanwhile("nothing", |_| {}, 1, [1, 1], deleted),
        meanwhile("cleaned", |w| edit(w, "fine"), 0, [0, 1], skipped),
        meanwhile("edited", |w| edit(w, "still blocked"), 1, [1, 1], deleted),
        meanwhile("removed", |w| w.message = None, 0, [0, 1], skipped),
        meanwhile(
            "author is staff",
            |w| w.author_roles = vec![STAFF_ROLE],
            0,
            [1, 1],
            Some(CompletionKind::Protected),
        ),
        meanwhile(
            "author is exempt",
            |w| w.author_roles = vec![BYPASS_ROLE],
            0,
            [0, 1],
            skipped,
        ),
        meanwhile("no access", |w| w.readable = false, 0, [0, 1], None),
    ];
    let mut wrong = Vec::new();
    for change in changes {
        for (when, violations) in [DECIDES, STARTS].into_iter().zip(change.violations) {
            let bench = Bench::new("blocked").await;
            bench.abandon(created("blocked"), when).await;
            bench.change(change.change);
            let result = bench.worker().await.process(created("blocked"), AT).await;
            let expected = (change.deletes, violations, change.settled);
            let found = (
                bench.deletes(),
                bench.violations().await,
                bench.settled().await,
            );
            eprintln!(
                "{:<18} deletes, count, claim: {found:?}, want {expected:?}",
                change.name
            );
            if found != expected {
                wrong.push((change.name, when, result));
            }
            if change.settled.is_none() {
                bench.change(|world| world.readable = true);
                let again = bench.worker().await;
                again.process(created("blocked"), AT).await;
                assert_eq!(
                    (bench.deletes(), bench.violations().await),
                    (1, 1),
                    "nothing was sent, so the next delivery finishes it"
                );
            }
            bench.close().await;
        }
    }
    assert!(wrong.is_empty(), "wrong after a change: {wrong:#?}");
}

#[tokio::test]
async fn recovery_rechecks_after_a_failed_target_read() {
    for clean in [true, false] {
        let bench = Bench::new("blocked").await;
        bench.abandon(created("blocked"), DECIDES).await;
        bench.change(|world| world.guild_readable = false);
        bench.worker().await.process(created("blocked"), AT).await;
        assert_eq!(
            (
                bench.deletes(),
                bench.violations().await,
                bench.settled().await
            ),
            (0, 0, None)
        );
        bench.change(|world| {
            world.guild_readable = true;
            if clean {
                edit(world, "fine");
            } else {
                world.author_roles.push(BYPASS_ROLE);
            }
        });
        bench.worker().await.process(created("blocked"), AT).await;
        assert_eq!(
            (
                bench.deletes(),
                bench.violations().await,
                bench.settled().await
            ),
            (0, 0, Some(CompletionKind::AlreadyProcessed))
        );
        bench.close().await;
    }
}

#[tokio::test]
async fn recovery_honors_bypass_granted_during_target_resolution() {
    let bench = Bench::new("blocked").await;
    bench.abandon(created("blocked"), DECIDES).await;
    bench.change(|world| world.grant_on_guild_read = Some(BYPASS_ROLE));
    bench.worker().await.process(created("blocked"), AT).await;
    assert_eq!(
        (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await
        ),
        (0, 0, Some(CompletionKind::AlreadyProcessed))
    );
    bench.close().await;
}

#[tokio::test]
async fn recovery_keeps_the_first_sanction_after_two_later_violations() {
    let bench = Bench::new("blocked").await;
    bench.abandon(created("blocked"), STARTS).await;
    let worker = bench.worker().await;
    two_more(&worker, "blocked").await;
    let first = worker.process(created("blocked"), AT).await;
    let timeouts = bench
        .rest
        .requests()
        .iter()
        .filter(|r| r.method == "PATCH")
        .count();
    assert_eq!(
        (bench.deletes(), bench.violations().await, timeouts),
        (3, 3, 1)
    );
    assert!(
        matches!(first.outcome, ActivationOutcome::Completed(receipt) if receipt.outcome == CompletionKind::Deleted)
    );
    bench.close().await;
}

#[tokio::test]
async fn recovery_remembers_a_repeat_interrupted_before_preservation() {
    use two_bot_core::automod_runtime::FunnelDisposition;
    let bench = Bench::new("echo").await;
    let worker = bench.worker().await;
    two_more(&worker, "echo").await;
    bench
        .crash_point(DECIDES, "pg_terminate_backend(pg_backend_pid())")
        .await;
    let lost = worker.process(created("echo"), AT).await;
    assert!(matches!(lost.outcome, ActivationOutcome::Retained(_)));
    bench.clear_crash_point().await;
    drop(worker);
    let replay = bench.worker().await.process(created("echo"), AT).await;
    assert_eq!(
        (
            replay.disposition,
            bench.deletes(),
            bench.violations().await,
            bench.settled().await
        ),
        (
            FunnelDisposition::CaptureOnly,
            1,
            1,
            Some(CompletionKind::Deleted)
        )
    );
    bench.close().await;
}

/// The first match of a message is the one that acts. An edit that matches
/// again only settles, and a crash before that must not turn it into a delete.
#[tokio::test]
async fn recovered_edit_of_a_counted_message_sends_nothing() {
    let bench = Bench::new("blocked").await;
    bench.change(|world| world.author_roles = vec![STAFF_ROLE]);
    let worker = bench.worker().await;
    worker.process(created("blocked"), AT).await;
    assert_eq!(bench.settled().await, Some(CompletionKind::Protected));

    bench.change(|world| {
        world.author_roles.clear();
        edit(world, "still blocked");
    });
    bench.abandon(edited(), SETTLES).await;
    bench.worker().await.process(edited(), AT).await;
    assert_eq!(
        (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await
        ),
        (0, 1, Some(CompletionKind::AlreadyProcessed))
    );
    bench.close().await;
}

/// An unfinished claim about a member blocks their erasure. Finishing it ends that.
#[tokio::test]
async fn recovered_claim_no_longer_blocks_an_erasure() {
    let bench = Bench::new("blocked").await;
    bench.abandon(created("blocked"), STARTS).await;
    let erase = async || {
        let actor = "automod-recovery-test";
        erase_member(
            bench.db.pool(),
            STAGING_GUILD_ID,
            AUTHOR,
            ErasureMode::Execute { actor },
        )
        .await
    };
    erase().await.expect_err("the claim is unfinished");
    let worker = bench.worker().await;
    worker.process(created("blocked"), AT).await;
    erase().await.unwrap();
    assert_eq!((bench.deletes(), bench.violations().await), (1, 0));
    bench.close().await;
}

/// Another Discord call has the send lane when the message comes (#3512). The message is
/// deleted and counted once, also if the bot restarts and Discord sends it again.
#[tokio::test]
async fn automod_deletes_once_while_another_call_has_the_send_lane() {
    let bench = Bench::new("blocked").await;
    let (gateway, server) = gateway("blocked").await;
    let store = session_store(bench.db.pool());
    let long = Duration::from_millis(1_500);
    let bot = run_while_another_call_has_the_lane(&bench, &gateway, long).await;
    wait_sequence(&store, 2).await;
    let deleted = (1, 1, Some(CompletionKind::Deleted));
    let effects = async || {
        (
            bench.deletes(),
            bench.violations().await,
            bench.settled().await,
        )
    };
    assert_eq!(effects().await, deleted);
    bot.abort();
    let _ = bot.await;

    let (restarted, _) = run_on_the_lane(&bench, &gateway).await;
    wait_sequence(&store, 3).await;
    assert_eq!(effects().await, deleted, "the replay does nothing");
    restarted.abort();
    let _ = restarted.await;
    server.abort();
    bench.close().await;
}

/// While automod waits, more messages come than the worker's queue holds. The gateway takes
/// only one connection, so that one has to stay until every message is processed.
#[tokio::test]
async fn messages_that_come_while_automod_waits_for_the_lane_are_all_processed() {
    const CLEAN: u64 = 80;
    let bench = Bench::new("blocked").await;
    // The gateway sends READY as sequence 1 and a leave as sequence 2 before these.
    let create = |seq, message| json!({"op": 0, "s": seq, "t": "MESSAGE_CREATE", "d": message});
    let mut messages = vec![create(3, message("blocked"))];
    messages.extend((0..CLEAN).map(|n| {
        let mut clean = message(&format!("clean {n}"));
        clean["id"] = json!((666_666_666_666_660_000 - n).to_string());
        create(4 + n, clean)
    }));
    let gateway = MockGateway::scripted_with_dispatches(false, false, None, false, messages).await;
    let long = Duration::from_millis(2_000);
    let bot = run_while_another_call_has_the_lane(&bench, &gateway.url, long).await;
    wait_sequence(&session_store(bench.db.pool()), 3 + CLEAN).await;

    assert!(!bot.is_finished(), "the shard stopped");
    assert_eq!((bench.deletes(), bench.violations().await), (1, 1));
    let kinds: Vec<(String, i64)> = sqlx::query_as(
        "SELECT result_json->>'outcome', count(*) FROM automod_delivery_claims
         GROUP BY 1 ORDER BY 2",
    )
    .fetch_all(bench.db.pool())
    .await
    .unwrap();
    let expected = [("deleted".into(), 1), ("accepted".into(), CLEAN as i64)];
    assert_eq!(kinds, expected);
    bot.abort();
    let _ = bot.await;
    gateway.task.abort();
    bench.close().await;
}
