#![cfg(test)]
//! Presses that arrive with RESUMED, while the bot still saves it and before it
//! opens the new session a cold cache needs (#3644).
//!
//! Real `/rsvp` commands run against a fake Discord gateway and REST API. The
//! fake keeps a session's dispatches for RESUME and starts a new one empty.

use super::*;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Mutex;
use tokio::sync::watch;
use twilight_model::channel::Channel;
use two_bot::voice_rooms::{RoomWrites, VoiceEventSink, VoiceRuntime, WriteGuard};
use two_bot_core::voice_rooms::CreatorChannel;
use two_bot_core::voice_text_channel::TextChannelPlan;
use two_bot_core::{ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_cutover::voice_rooms::PgRoomStore;
use two_bot_discord::interactions::InteractionRuntime;
use two_bot_discord::voice_rooms::{RoomChannelAttributes, RoomHttpError};
use two_bot_discord::ActionExecutor;

use crate::discord_test_common::{MockRest, ScriptedResponse};
use crate::membership::Membership;
use crate::voice_snapshot::{new_shared_cache, read_voice_total};

const HOME: &str = "444444444444444444";
const HOME_ID: u64 = 444_444_444_444_444_444;

/// Pressed while the bot is down, so RESUME replays them.
const DOWN: RangeInclusive<u64> = 101..=102;
/// In the same write as RESUMED.
const BUFFERED: RangeInclusive<u64> = 201..=205;
/// Pressed after recovery.
const FRESH: RangeInclusive<u64> = 501..=501;

/// How the resumed connection ends while the bot still saves RESUMED.
#[derive(Clone, Copy, PartialEq)]
enum End {
    /// The connection goes away. The session can be resumed.
    Cut,
    /// Discord asks for a new connection (opcode 7). So can this one.
    Reconnect,
    /// Close code 4009, or opcode 9 without resume: the session is gone.
    TimedOut,
    Invalid,
}

#[derive(Default)]
struct World {
    /// Every dispatch of every session. A press is offered once it is in here.
    sessions: Vec<Vec<Value>>,
    /// Dispatches flushed to the bot's socket, by session.
    written: Vec<usize>,
    /// `(opcode, session, sequence)` of every IDENTIFY and RESUME.
    opened: Vec<(u64, usize, u64)>,
    opened_at: Vec<tokio::time::Instant>,
    /// Offer the buffered presses with the next RESUMED.
    press_with_resumed: bool,
    end: Option<End>,
    /// No session before this one can be resumed.
    oldest: usize,
}

impl World {
    fn push(&mut self, session: usize, kind: &str, data: Value) {
        let log = &mut self.sessions[session];
        let sequence = log.len() as u64 + 1;
        log.push(json!({"op":0,"s":sequence,"t":kind,"d":data}));
    }

    fn press(&mut self, session: usize, ids: RangeInclusive<u64>) {
        for id in ids {
            let mut press = rsvp::interaction(id, "going");
            press["d"]["guild_id"] = json!(HOME);
            press["d"]["member"]["user"]["id"] = json!((10_000 + id).to_string());
            self.push(session, "INTERACTION_CREATE", press["d"].take());
        }
    }
}

#[derive(Clone)]
struct Discord {
    url: String,
    world: Arc<Mutex<World>>,
    news: watch::Sender<()>,
}

impl Discord {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let discord = Self {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            world: Arc::default(),
            news: watch::channel(()).0,
        };
        let server = discord.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                if let Ok((_, ws)) = ServerBuilder::new().accept(stream).await {
                    server.connection(ws).await;
                }
            }
        });
        discord
    }

    async fn connection(&self, mut ws: tokio_websockets::WebSocketStream<tokio::net::TcpStream>) {
        let mut news = self.news.subscribe();
        let hello = json!({"op":10,"d":{"heartbeat_interval":41250}});
        let _ = ws.send(Message::text(hello.to_string())).await;
        let mut stream: Option<(usize, usize)> = None;
        loop {
            news.borrow_and_update();
            let end = self.world.lock().unwrap().end.take();
            let farewell = match end {
                None => None,
                Some(End::Cut) => return,
                Some(End::Reconnect) => Some(Message::text("{\"op\":7,\"d\":null}".to_owned())),
                Some(End::Invalid) => Some(Message::text("{\"op\":9,\"d\":false}".to_owned())),
                Some(End::TimedOut) => {
                    let code = tokio_websockets::CloseCode::try_from(4009).unwrap();
                    Some(Message::close(Some(code), ""))
                }
            };
            if let Some(farewell) = farewell {
                let _ = ws.send(farewell).await;
                stream = None;
            }
            if let Some((session, next)) = stream {
                // Everything on offer goes out in one write.
                let packets = self.see(|world| world.sessions[session][next..].to_vec());
                for packet in &packets {
                    if ws.feed(Message::text(packet.to_string())).await.is_err() {
                        return;
                    }
                }
                if ws.flush().await.is_err() {
                    return;
                }
                let next = next + packets.len();
                self.world.lock().unwrap().written[session] = next;
                stream = Some((session, next));
            }
            tokio::select! {
                _ = news.changed() => {}
                message = ws.next() => {
                    let Some(Ok(message)) = message else { return };
                    let Some(text) = message.as_text() else { continue };
                    let packet: Value = serde_json::from_str(text).unwrap();
                    if packet["op"] == 1 {
                        let ack = Message::text("{\"op\":11,\"d\":null}".to_owned());
                        let _ = ws.send(ack).await;
                    } else if let Some(from) = self.open(&packet) {
                        stream = Some(from);
                    } else if packet["op"] == 6 {
                        let invalid = Message::text("{\"op\":9,\"d\":false}".to_owned());
                        let _ = ws.send(invalid).await;
                    }
                }
            }
        }
    }

    fn open(&self, packet: &Value) -> Option<(usize, usize)> {
        let mut world = self.world.lock().unwrap();
        if matches!(packet["op"].as_u64(), Some(2 | 6)) {
            world.opened_at.push(tokio::time::Instant::now());
        }
        match packet["op"].as_u64() {
            Some(2) => {
                let session = world.sessions.len();
                world.opened.push((2, session, 0));
                world.sessions.push(Vec::new());
                world.written.push(0);
                let mut hello = ready(&self.url, &format!("session-{session}"));
                hello["d"]["guilds"] = json!([{"id":HOME,"unavailable":true}]);
                world.push(session, "READY", hello["d"].take());
                let guild = include_str!("../../tests/fixtures/voice_guild.json")
                    .replace("\"100\"", &format!("\"{HOME}\""));
                let guild = serde_json::from_str(&guild).unwrap();
                world.push(session, "GUILD_CREATE", guild);
                Some((session, 0))
            }
            Some(6) => {
                let sequence = packet["d"]["seq"].as_u64().unwrap();
                let name = packet["d"]["session_id"].as_str().unwrap();
                let session: usize = name["session-".len()..].parse().unwrap();
                world.opened.push((6, session, sequence));
                if session < world.oldest {
                    return None;
                }
                world.push(session, "RESUMED", json!({}));
                if std::mem::take(&mut world.press_with_resumed) {
                    world.press(session, BUFFERED);
                }
                Some((session, usize::try_from(sequence).unwrap()))
            }
            _ => None,
        }
    }

    fn change<T>(&self, change: impl FnOnce(&mut World) -> T) -> T {
        let result = change(&mut self.world.lock().unwrap());
        self.news.send_replace(());
        result
    }

    fn see<T>(&self, look: impl FnOnce(&World) -> T) -> T {
        look(&self.world.lock().unwrap())
    }

    fn press(&self, ids: RangeInclusive<u64>) {
        self.change(|world| world.press(world.sessions.len() - 1, ids));
    }

    fn identifies(&self) -> usize {
        self.see(|world| world.opened.iter().filter(|open| open.0 == 2).count())
    }
}

/// Discord's REST API. It accepts one acknowledgement per press.
async fn rest() -> MockRest {
    let acknowledged = Mutex::new(std::collections::HashSet::new());
    MockRest::with_responder(move |request| {
        let path = request.path.as_str();
        match request.method.as_str() {
            "GET" if path.contains("/members/") => {
                let user = path.rsplit('/').next().unwrap();
                ScriptedResponse::json(200, json!({"user":{"id":user},"roles":[]}))
            }
            "GET" if path.contains("scheduled-events") => ScriptedResponse::json(
                200,
                json!({"id":"1546451670500642999","guild_id":HOME,"status":1}),
            ),
            "GET" => ScriptedResponse::json(200, json!({"id":"1111"})),
            "PUT" => ScriptedResponse::status(200),
            _ if path.ends_with("/callback") => {
                if acknowledged.lock().unwrap().insert(path.to_owned()) {
                    ScriptedResponse::status(204)
                } else {
                    ScriptedResponse::json(
                        400,
                        json!({"code":40060,"message":"Interaction has already been acknowledged."}),
                    )
                }
            }
            _ => ScriptedResponse::json(200, json!({"id":"99"})),
        }
    })
    .await
}

/// What the member of each press saw: `(acknowledgements, final replies)`.
fn answers(rest: &MockRest) -> BTreeMap<u64, (usize, usize)> {
    let mut answers = BTreeMap::<u64, (usize, usize)>::new();
    for request in rest.requests() {
        let Some((_, token)) = request.path.split_once("mock-rsvp-") else {
            continue;
        };
        let id = token.split('/').next().unwrap().parse().unwrap();
        let answer = answers.entry(id).or_default();
        if request.path.ends_with("/callback") {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["type"], 5, "a deferred reply");
            answer.0 += 1;
        } else {
            assert_eq!(request.method, "PATCH");
            let body = String::from_utf8(request.body).unwrap();
            assert!(body.contains("RSVP saved: going"), "{body}");
            answer.1 += 1;
        }
    }
    answers
}

#[derive(Clone)]
struct Writes;

impl RoomWrites for Writes {
    async fn create(
        &self,
        _: u64,
        _: &str,
        _: &RoomChannelAttributes,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        Err(RoomHttpError::InvalidRequest)
    }
    async fn move_member(
        &self,
        _: u64,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn disconnect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn deny_connect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn delete(&self, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn rename(&self, _: u64, _: &str) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn set_user_limit(&self, _: u64, _: u32, _: WriteGuard) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn download_attachment(&self, _: &str, _: usize) -> Result<Vec<u8>, RoomHttpError> {
        Err(RoomHttpError::InvalidRequest)
    }
    async fn create_companion(
        &self,
        _: &TextChannelPlan,
        _: u64,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        Err(RoomHttpError::InvalidRequest)
    }
    async fn grant_companion_view(
        &self,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn revoke_companion_view(
        &self,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        Ok(())
    }
}

/// What one process keeps in memory.
#[derive(Clone)]
struct Memory {
    cache: Arc<two_bot_discord::SharedCache>,
    voice: Arc<VoiceRuntime<PgRoomStore, Writes>>,
    membership: Arc<Membership>,
}

impl Memory {
    fn cold(db: &TestDb) -> Self {
        let rooms = PgRoomStore::new(db.pool.clone());
        let make = move || (rooms.clone(), Writes);
        Self {
            cache: new_shared_cache(),
            voice: Arc::new(VoiceRuntime::new(make, Duration::from_millis(10), true)),
            membership: Arc::default(),
        }
    }

    /// Voice, the server list and the voice snapshot all work.
    async fn recovered(&self) {
        until("the server snapshot arrives", || {
            self.membership.can_tell() && read_voice_total(&self.cache, HOME_ID) == Ok(0)
        })
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.voice.worker_status(HOME_ID).await.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("voice starts its worker");
    }
}

struct Bot {
    runner: JoinHandle<Result<(), sqlx::Error>>,
    state: Arc<RwLock<GatewayState>>,
    stop: watch::Sender<bool>,
}

impl Bot {
    async fn start(db: &TestDb, discord: &Discord, rest: &MockRest, memory: &Memory) -> Self {
        ensure_crypto_provider();
        let saved = load_boot_session(&db.store).await.unwrap();
        let intents = two_bot_discord::gateway_intents(false);
        let url = Some(discord.url.as_str());
        let shard = crate::gateway::build_shard(TOKEN.into(), intents, saved.as_ref(), url);
        let buffer = GatewayFunnelBuffer::from_milestones(db.store.milestones().await.unwrap());
        let pipeline = Arc::new(two_bot_discord::OrderedLevelingPipeline::with_shared_cache(
            buffer.clone(),
            None,
            two_bot_discord::NoInvites,
            buffer,
            memory.cache.clone(),
        ));
        let gates = RouterGates {
            configured_guild: Some(HOME_ID),
            announcements: true,
            scorecard: true,
            automations: true,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        };
        let interactions = Arc::new(InteractionRuntime::with_router(
            InteractionRouter::new(gates),
            db.pool.clone(),
            ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin())).unwrap(),
            0,
            ClassifierConfig::default(),
        ));
        let state = Arc::new(RwLock::new(GatewayState::Armed));
        let mut shard_state = crate::gateway::ShardState::from(Arc::clone(&state));
        shard_state.membership = Some(Arc::clone(&memory.membership));
        let (stop, stopping) = watch::channel(false);
        let runner = tokio::spawn(run_shard(
            shard,
            pipeline,
            shard_state,
            db.store.clone(),
            Some(interactions),
            None,
            None,
            None,
            Some(Arc::clone(&memory.voice) as Arc<dyn VoiceEventSink>),
            crate::server::shutdown_requested(stopping),
        ));
        Self {
            runner,
            state,
            stop,
        }
    }

    async fn stop(self) {
        self.stop.send_replace(true);
        self.runner.await.unwrap().unwrap();
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// A first process that ran and stopped, with presses waiting at Discord.
struct Down {
    db: TestDb,
    discord: Discord,
    rest: MockRest,
    memory: Memory,
}

impl Down {
    async fn new() -> Self {
        Self::with(TestDb::with_pool_max(6).await).await
    }

    /// For a test that holds up saves: they share one lock per database.
    async fn alone() -> Self {
        Self::with(TestDb::exclusive_with_pool_max(6).await).await
    }

    async fn with(mut db: TestDb) -> Self {
        db.store = GatewaySessionStore::new(db.pool.clone(), HOME.to_owned(), 0)
            .with_resume_policy(db.store.resume_policy());
        PgRoomStore::new(db.pool.clone())
            .add_creator(&CreatorChannel::new(HOME_ID, 200))
            .await
            .unwrap();
        let (discord, rest, memory) = (Discord::new().await, rest().await, Memory::cold(&db));
        let bot = Bot::start(&db, &discord, &rest, &memory).await;
        memory.recovered().await;
        wait_connected(&bot.state).await;
        bot.stop().await;
        discord.change(|world| {
            world.press(0, DOWN);
            world.press_with_resumed = true;
        });
        Self {
            db,
            discord,
            rest,
            memory,
        }
    }

    async fn start(&self, memory: &Memory) -> Bot {
        Bot::start(&self.db, &self.discord, &self.rest, memory).await
    }

    async fn answered(&self, ids: RangeInclusive<u64>) {
        until(&format!("final replies for {ids:?}"), || {
            let answers = answers(&self.rest);
            let mut ids = ids.clone();
            ids.all(|id| answers.get(&id).is_some_and(|answer| answer.1 > 0))
        })
        .await;
    }

    /// Each press got one acknowledgement and one final reply, and changed its
    /// member's RSVP once, in the order Discord sent them.
    async fn each_press_once(&self) {
        self.each_press_once_replaying(0..=0).await;
    }

    /// As above, but a later process got the presses in `again` once more.
    /// Discord refuses their second acknowledgement.
    async fn each_press_once_replaying(&self, again: RangeInclusive<u64>) {
        let ids: Vec<u64> = DOWN.chain(BUFFERED).chain(FRESH).collect();
        let once: BTreeMap<_, _> = ids
            .iter()
            .map(|id| (*id, (1 + usize::from(again.contains(id)), 1)))
            .collect();
        assert_eq!(answers(&self.rest), once);
        let actors: Vec<String> =
            sqlx::query_scalar("SELECT actor_id FROM announcements_audit_log ORDER BY created_at")
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
        let members: Vec<_> = ids.iter().map(|id| (10_000 + id).to_string()).collect();
        assert_eq!(actors, members);
    }

    /// Every save waits for as long as this transaction is open.
    async fn hold_saves(&self) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut hold = self.db.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM gateway_sessions FOR UPDATE")
            .execute(&mut *hold)
            .await
            .unwrap();
        hold
    }

    /// The buffered presses are answered although nothing is saved yet, and
    /// the bot keeps the resumed session for as long as that lasts.
    async fn answered_before_the_save(&self) {
        let started = tokio::time::Instant::now();
        self.answered(BUFFERED).await;
        eprintln!(
            "TRACE answered while saves wait, after {:?}",
            started.elapsed()
        );
        assert_eq!(
            self.discord.identifies(),
            1,
            "no new session before the save"
        );
        let saved = self.db.store.load().await.unwrap().unwrap();
        assert_eq!(saved.sequence, 2, "nothing is saved yet");
    }

    async fn finish(self, bot: Bot, memory: &Memory, again: RangeInclusive<u64>, name: &str) {
        memory.recovered().await;
        wait_connected(&bot.state).await;
        self.discord.press(FRESH);
        self.answered(FRESH).await;
        self.trace(name);
        self.each_press_once_replaying(again).await;
        let session = self.discord.see(|world| world.sessions.len() - 1);
        self.saved(session).await;
        bot.stop().await;
        self.close().await;
    }

    /// Everything Discord sent on `session` is saved.
    async fn saved(&self, session: usize) {
        let log = self.discord.see(|world| world.sessions[session].len());
        wait_sequence(&self.db.store, log as u64).await;
        let saved = self.db.store.load().await.unwrap().unwrap();
        assert_eq!(saved.session_id, format!("session-{session}"));
    }

    /// Offered, written to the socket and answered are separate facts.
    fn trace(&self, name: &str) {
        self.discord.see(|world| {
            let ids = |packets: &[Value]| -> Vec<String> {
                let presses = packets.iter().filter(|p| p["t"] == "INTERACTION_CREATE");
                presses
                    .map(|p| p["d"]["id"].as_str().unwrap().to_owned())
                    .collect()
            };
            for (session, log) in world.sessions.iter().enumerate() {
                let written = &log[..world.written[session]];
                eprintln!(
                    "TRACE {name} session={session} offered={:?} written={:?}",
                    ids(log),
                    ids(written)
                );
            }
            eprintln!(
                "TRACE {name} opened={:?} answers={:?}",
                world.opened,
                answers(&self.rest)
            );
            let since = |at: tokio::time::Instant| {
                at.saturating_duration_since(world.opened_at[1]).as_millis()
            };
            let requests = self.rest.requests();
            let acknowledged: Vec<_> = requests
                .iter()
                .filter(|request| request.path.ends_with("/callback"))
                .map(|request| since(request.received_at))
                .collect();
            eprintln!(
                "TRACE {name} ms after RESUME: opened={:?} acknowledged={acknowledged:?}",
                world
                    .opened_at
                    .iter()
                    .map(|at| since(*at))
                    .collect::<Vec<_>>()
            );
        });
    }

    async fn close(self) {
        self.rest.shutdown().await;
        self.db.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presses_that_arrive_with_a_cold_resume_are_answered_once() {
    let down = Down::new().await;
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    memory.recovered().await;
    wait_connected(&bot.state).await;
    down.discord.press(FRESH);
    down.answered(FRESH).await;
    down.trace("cold");
    assert_eq!(down.discord.identifies(), 2, "one new session");
    down.each_press_once().await;
    down.saved(1).await;
    bot.stop().await;
    down.close().await;
}

/// The control: nothing asks for a new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presses_that_arrive_with_a_warm_resume_are_answered_once() {
    let down = Down::new().await;
    let bot = down.start(&down.memory).await;
    down.answered(BUFFERED).await;
    wait_connected(&bot.state).await;
    down.discord.press(FRESH);
    down.answered(FRESH).await;
    down.trace("warm");
    assert_eq!(down.discord.identifies(), 1, "the session is kept");
    down.memory.recovered().await;
    down.each_press_once().await;
    down.saved(0).await;
    bot.stop().await;
    down.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_save_delays_neither_the_answers_nor_changes_the_order() {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let hold = down.hold_saves().await;
    let bot = down.start(&memory).await;
    down.answered_before_the_save().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(down.discord.identifies(), 1, "the save is still pending");
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.finish(bot, &memory, 0..=0, "slow save").await;
}

/// RESUMED cannot be saved, so the bot stops. The next process gets the same
/// presses again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_save_keeps_the_cursor_and_repeats_no_effect() {
    let down = Down::alone().await;
    // READY, the server and the two replayed presses come before it.
    let resumed = 5;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION refuse_resumed() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.seq >= {resumed} THEN RAISE EXCEPTION 'fixture save failure'; END IF;
         RETURN NEW; END; $$;
         CREATE TRIGGER refuse_resumed BEFORE INSERT OR UPDATE ON gateway_sessions
         FOR EACH ROW EXECUTE FUNCTION refuse_resumed();"
    )))
    .execute(&down.db.pool)
    .await
    .unwrap();
    let hold = down.hold_saves().await;
    let bot = down.start(&Memory::cold(&down.db)).await;
    down.answered_before_the_save().await;
    hold.rollback().await.unwrap();
    let error = bot.runner.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("fixture save failure"),
        "{error}"
    );
    let saved = down.db.store.load().await.unwrap().unwrap();
    assert_eq!(
        (saved.session_id.as_str(), saved.sequence),
        ("session-0", resumed - 1)
    );
    sqlx::raw_sql("DROP TRIGGER refuse_resumed ON gateway_sessions")
        .execute(&down.db.pool)
        .await
        .unwrap();
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    down.finish(bot, &memory, BUFFERED, "failed save").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_save_saves_the_presses_it_answered() {
    let down = Down::alone().await;
    let hold = down.hold_saves().await;
    let bot = down.start(&Memory::cold(&down.db)).await;
    down.answered_before_the_save().await;
    bot.stop.send_replace(true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    hold.rollback().await.unwrap();
    bot.stop().await;
    down.saved(0).await;
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    down.finish(bot, &memory, 0..=0, "stop").await;
}

/// The process dies with its answers sent and nothing saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_during_the_save_repeats_no_effect() {
    let down = Down::alone().await;
    let mut hold = down.hold_saves().await;
    let bot = down.start(&Memory::cold(&down.db)).await;
    down.answered_before_the_save().await;
    bot.runner.abort();
    let _ = bot.runner.await;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let ended = sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pg_blocking_pids(pid) @> ARRAY[$1]",
    )
    .bind(holder)
    .execute(&down.db.admin)
    .await
    .unwrap();
    assert_eq!(ended.rows_affected(), 1, "the save dies with its process");
    hold.rollback().await.unwrap();
    assert_eq!(down.db.store.load().await.unwrap().unwrap().sequence, 2);
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    down.finish(bot, &memory, 101..=205, "crash").await;
}

/// More dispatches than the bot can keep up with do not hold up the new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steady_input_does_not_postpone_the_new_session() {
    let down = Down::new().await;
    let memory = Memory::cold(&down.db);
    let started = tokio::time::Instant::now();
    let bot = down.start(&memory).await;
    until("RESUME", || {
        down.discord.see(|world| world.opened.len() == 2)
    })
    .await;
    let mut sent = 0;
    tokio::time::timeout(Duration::from_secs(15), async {
        while down.discord.identifies() == 1 {
            down.discord.change(|world| {
                for _ in 0..20 {
                    let mut packet = leave(0);
                    packet["d"]["guild_id"] = json!(HOME);
                    world.push(0, "GUILD_MEMBER_REMOVE", packet["d"].take());
                }
            });
            sent += 20;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the new session opens");
    let read = down.db.store.load().await.unwrap().unwrap().sequence;
    eprintln!(
        "TRACE steady input: new session after {:?}, offered {sent}, saved so far {read}",
        started.elapsed()
    );
    down.finish(bot, &memory, 0..=0, "steady input").await;
}

async fn connection_ends_during_the_save(end: End, name: &str) {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let hold = down.hold_saves().await;
    let bot = down.start(&memory).await;
    down.answered_before_the_save().await;
    down.discord.change(|world| {
        world.end = Some(end);
        world.oldest = usize::from(matches!(end, End::TimedOut | End::Invalid));
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    memory.recovered().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(down.discord.identifies(), 2, "one new session, not two");
    down.finish(bot, &memory, 0..=0, name).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Cut, "cut").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reconnect_request_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Reconnect, "reconnect").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_session_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::TimedOut, "timed out").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_session_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Invalid, "invalid").await;
}
