#![cfg(test)]
//! Presses that arrive with RESUMED, while the bot still saves it and before it
//! opens the new session a cold cache needs (#3644).
//!
//! Real `/rsvp` commands and onboarding menu choices run against a fake Discord
//! gateway and REST API. The fake keeps a session's dispatches for RESUME and
//! starts a new one empty.

use super::*;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Mutex;
use tokio::sync::watch;
use twilight_model::channel::Channel;
use two_bot::voice_rooms::{RoomWrites, VoiceEventSink, VoiceRuntime, WriteGuard};
use two_bot_core::onboarding::{EVENT_CHANNEL_ROUTED, SESSION_SELECT_ID};
use two_bot_core::send_admission::{PgSendAdmission, SendAdmission as _};
use two_bot_core::voice_rooms::CreatorChannel;
use two_bot_core::voice_text_channel::TextChannelPlan;
use two_bot_core::{ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_cutover::voice_rooms::PgRoomStore;
use two_bot_discord::interactions::InteractionRuntime;
use two_bot_discord::voice_rooms::{RoomChannelAttributes, RoomHttpError};
use two_bot_discord::ActionExecutor;

use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use crate::membership::Membership;
use crate::onboarding::OnboardingRuntime;
use crate::voice_snapshot::{new_shared_cache, read_voice_total};

const HOME: &str = "444444444444444444";
const HOME_ID: u64 = 444_444_444_444_444_444;
/// Another server that the bot is in.
const OTHER: &str = "555555555555555555";
const EVENT: &str = "1546451670500642999";
const EVENT_ID: u64 = 1_546_451_670_500_642_999;
const JOINED: &str = "2026-01-01T00:00:00.000000+00:00";

/// Pressed while the bot is down, so RESUME replays them.
const DOWN: RangeInclusive<u64> = 101..=102;
/// In the same write as RESUMED.
const BUFFERED: RangeInclusive<u64> = 201..=205;
/// Pressed while the bot recovers, behind events that are not presses.
const LATE: RangeInclusive<u64> = 301..=304;
/// Pressed after recovery.
const FRESH: RangeInclusive<u64> = 501..=501;

/// Onboarding menu choices. This one is made while the bot is down.
const SLOW_CHOICE: u64 = 103;
/// How long Discord takes for what is slow.
const SLOW: Duration = Duration::from_secs(3);
/// Right behind the buffered presses.
const CHOICE: u64 = 206;
/// Made after recovery.
const FRESH_CHOICE: u64 = 502;

/// What came of an onboarding choice.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    /// Acknowledged, recorded and answered, once each.
    Routed,
    /// Another process got it again. Discord refused the second
    /// acknowledgement, so the member is asked to choose again.
    AskedAgain,
    /// A lost connection ended it while the send lane was free; the member was
    /// told it was not saved and to choose again.
    CutOff,
    /// A lost connection ended it while the send lane stayed held, so no answer
    /// could leave.
    Cancelled,
}

/// How a connection ends.
#[derive(Clone, Copy, PartialEq)]
enum End {
    /// The connection goes away without a close frame. Twilight resumes the
    /// session and does not report it, so nothing is cancelled.
    Cut,
    /// Discord asks for a new connection (opcode 7). The session can be resumed.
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
    offered_at: BTreeMap<u64, tokio::time::Instant>,
    /// Offer the buffered presses with the next RESUMED.
    press_with_resumed: bool,
    end: Option<End>,
    /// Discord got a RESUME, and does not answer it for as long as it hesitates.
    asked: bool,
    hesitates: bool,
    /// Discord asks for a heartbeat behind the next events that it sends.
    asks: bool,
    /// The event up to which the bot had read, and when, by each of its heartbeats.
    /// Of one that has to wait for its answer, only when it came.
    heartbeats: Vec<(Option<u64>, tokio::time::Instant)>,
    /// What Discord sends on the first session does not reach the bot for as long
    /// as this lasts.
    in_transit: bool,
    /// More arrives on the first session just as Discord answers a heartbeat, so it
    /// follows right behind the answer.
    behind_answer: bool,
    /// People go on while the bot has neither session open.
    between_sessions: bool,
    /// No session before this one can be resumed.
    oldest: usize,
    /// A new session lists [`OTHER`] too.
    in_other: bool,
    /// Discord answers an acknowledgement this long after it got it.
    slow_acks: Duration,
    /// Discord is slow to tell the bot about the members who made these choices.
    slow_choices: Vec<u64>,
    /// How Discord answers the next final reply, if not at once.
    reply: Option<ScriptedResponse>,
    /// The next RESUME gets only what the bot missed. The test sends RESUMED later.
    resumed_later: bool,
    /// The bot's calls to Discord share one lane, as in production.
    one_lane: bool,
    /// What a process that died had claimed of the lane stays claimed for a minute. The
    /// tests do not wait for that, so the next one gets another lane.
    crashes: usize,
}

impl World {
    fn push(&mut self, session: usize, kind: &str, data: Value) {
        let log = &mut self.sessions[session];
        let sequence = log.len() as u64 + 1;
        log.push(json!({"op":0,"s":sequence,"t":kind,"d":data}));
    }

    fn press(&mut self, session: usize, ids: RangeInclusive<u64>) {
        for id in ids {
            self.answer(session, id, id, "going");
        }
    }

    /// Press `id` comes from the member of press `by`.
    fn answer(&mut self, session: usize, id: u64, by: u64, status: &str) {
        let mut press = rsvp::interaction(id, status);
        press["d"]["guild_id"] = json!(HOME);
        press["d"]["member"]["user"]["id"] = json!(member(by));
        self.offered_at.insert(id, tokio::time::Instant::now());
        self.push(session, "INTERACTION_CREATE", press["d"].take());
    }

    /// Events that are not presses.
    fn noise(&mut self, session: usize, count: usize) {
        for _ in 0..count {
            let deleted = json!({"id":"7","channel_id":"10","guild_id":HOME});
            self.push(session, "MESSAGE_DELETE", deleted);
        }
    }

    /// Status changes, which are not saved.
    fn idle(&mut self, session: usize, count: usize) {
        for _ in 0..count {
            let idle = json!({"user":{"id":"7"},"guild_id":HOME,"status":"idle",
                "activities":[],"client_status":{}});
            self.push(session, "PRESENCE_UPDATE", idle);
        }
    }

    /// The first message of a member of their own.
    fn say(&mut self, session: usize, id: u64) {
        let message = json!({
            "id":(EVENT_ID + id).to_string(),"channel_id":"12","guild_id":HOME,"type":0,
            "author":{"id":member(id),"username":"mock-member","discriminator":"0","bot":false},
            "member":{"roles":[],"deaf":false,"mute":false,"flags":0,"joined_at":JOINED},
            "timestamp":wire_now(),"edited_timestamp":null,"content":id.to_string(),
            "tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],
            "attachments":[],"embeds":[],"pinned":false,"flags":0
        });
        self.push(session, "MESSAGE_CREATE", message);
    }

    fn join(&mut self, session: usize, id: u64) {
        let join = json!({
            "guild_id":HOME,"roles":[],"deaf":false,"mute":false,"flags":0,"pending":false,
            "user":{"id":member(id),"username":"mock-member","discriminator":"0","bot":false},
            "joined_at":wire_now()
        });
        self.push(session, "GUILD_MEMBER_ADD", join);
    }

    /// The bot is in this server, and it is available.
    fn server(&mut self, session: usize, id: &str) {
        let guild = include_str!("../../tests/fixtures/voice_guild.json")
            .replace("\"100\"", &format!("\"{id}\""));
        let guild = serde_json::from_str(&guild).unwrap();
        self.push(session, "GUILD_CREATE", guild);
    }

    fn choose(&mut self, session: usize, id: u64) {
        let mut choice = rsvp::interaction(id, "going");
        let packet = &mut choice["d"];
        packet["guild_id"] = json!(HOME);
        packet["token"] = json!(format!("mock-choice-{id}"));
        packet["member"]["user"]["id"] = json!(member(id));
        packet["type"] = json!(3);
        packet["data"] =
            json!({"custom_id":SESSION_SELECT_ID,"component_type":3,"values":["find-players"]});
        self.offered_at.insert(id, tokio::time::Instant::now());
        self.push(session, "INTERACTION_CREATE", packet.take());
    }
}

/// Now, as Discord writes it.
fn wire_now() -> String {
    two_bot_core::now_iso().replace('Z', "000+00:00")
}

fn member(id: u64) -> String {
    (10_000 + id).to_string()
}

type Transaction = sqlx::Transaction<'static, sqlx::Postgres>;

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
                // What is written counts as sent, so the kernel must not hold it back.
                stream.set_nodelay(true).unwrap();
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
                let (packets, asks) = {
                    let mut world = self.world.lock().unwrap();
                    let packets = world.sessions[session][next..].to_vec();
                    let asks = !packets.is_empty() && std::mem::take(&mut world.asks);
                    (packets, asks)
                };
                let mut heartbeats = 0;
                while session == 0 && !packets.is_empty() && self.see(|world| world.in_transit) {
                    tokio::select! {
                        _ = news.changed() => {}
                        // The answer to a heartbeat follows what was sent before it.
                        message = ws.next() => match message {
                            Some(Ok(_)) => {
                                heartbeats += 1;
                                let now = tokio::time::Instant::now();
                                self.change(|world| world.heartbeats.push((None, now)));
                            }
                            _ => return,
                        }
                    }
                }
                for packet in &packets {
                    if ws.feed(Message::text(packet.to_string())).await.is_err() {
                        return;
                    }
                }
                if asks {
                    let ask = Message::text("{\"op\":1,\"d\":null}".to_owned());
                    let _ = ws.feed(ask).await;
                }
                for _ in 0..heartbeats {
                    let ack = Message::text("{\"op\":11,\"d\":null}".to_owned());
                    let _ = ws.feed(ack).await;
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
                        self.change(|world| {
                            let now = tokio::time::Instant::now();
                            world.heartbeats.push((packet["d"].as_u64(), now));
                            if std::mem::take(&mut world.behind_answer) {
                                world.say(0, 616);
                                world.press(0, 301..=301);
                                world.join(0, 626);
                            }
                        });
                        // Goes out in one write with what follows it.
                        let ack = Message::text("{\"op\":11,\"d\":null}".to_owned());
                        let _ = ws.feed(ack).await;
                        if stream.is_none() && ws.flush().await.is_err() {
                            return;
                        }
                        continue;
                    }
                    if packet["op"] == 6 {
                        self.world.lock().unwrap().asked = true;
                        while self.see(|world| world.hesitates) {
                            news.changed().await.unwrap();
                        }
                    }
                    if let Some(from) = self.open(&packet) {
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
                if std::mem::take(&mut world.between_sessions) {
                    world.say(0, 615);
                    world.press(0, 301..=301);
                    world.join(0, 625);
                }
                world.opened.push((2, session, 0));
                world.sessions.push(Vec::new());
                world.written.push(0);
                let mut hello = ready(&self.url, &format!("session-{session}"));
                let servers = &[HOME, OTHER][..1 + usize::from(world.in_other)];
                hello["d"]["guilds"] = servers
                    .iter()
                    .map(|id| json!({"id":id,"unavailable":true}))
                    .collect();
                world.push(session, "READY", hello["d"].take());
                for id in servers {
                    world.server(session, id);
                }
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
                if !std::mem::take(&mut world.resumed_later) {
                    world.push(session, "RESUMED", json!({}));
                }
                if std::mem::take(&mut world.press_with_resumed) {
                    world.press(session, BUFFERED);
                    world.choose(session, CHOICE);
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

    /// Returns the choice that was made with the RSVP. With one lane there is none: a
    /// choice does not wait for its turn there yet, and would be lost (#3793).
    fn press_fresh(&self) -> Option<u64> {
        self.change(|world| {
            let session = world.sessions.len() - 1;
            world.press(session, FRESH);
            let choice = (!world.one_lane).then_some(FRESH_CHOICE);
            if let Some(id) = choice {
                world.choose(session, id);
            }
            choice
        })
    }

    /// Send events in one write, and ask how far the bot has read behind them. Returns
    /// the last of them.
    fn send_all(&self, session: usize, offer: impl FnOnce(&mut World)) -> u64 {
        self.change(|world| {
            offer(world);
            world.asks = true;
            world.sessions[session].len() as u64
        })
    }

    /// When the bot had read everything up to this event of [`Self::send_all`].
    fn read(&self, last: u64) -> Option<tokio::time::Instant> {
        self.see(|world| {
            let mut heartbeats = world.heartbeats.iter();
            let found = heartbeats.find(|(read, _)| *read == Some(last));
            found.map(|(_, at)| *at)
        })
    }

    fn switched(&self) -> bool {
        self.see(|world| world.written.get(1).is_some_and(|written| *written > 0))
    }

    fn identifies(&self) -> usize {
        self.see(|world| world.opened.iter().filter(|open| open.0 == 2).count())
    }
}

/// Discord's REST API. It accepts one acknowledgement per press.
async fn rest(world: Arc<Mutex<World>>) -> MockRest {
    let acknowledged = Mutex::new(std::collections::HashSet::new());
    MockRest::with_responder(move |request| {
        let path = request.path.as_str();
        match request.method.as_str() {
            "GET" if path.contains("/members/") => {
                let user = path.rsplit('/').next().unwrap();
                let found = ScriptedResponse::json(200, json!({"user":{"id":user},"roles":[]}));
                let world = world.lock().unwrap();
                if world.slow_choices.iter().any(|id| user == member(*id)) {
                    return found.delayed(SLOW);
                }
                found
            }
            "GET" if path.ends_with(&format!("/guilds/{HOME}")) => {
                ScriptedResponse::json(200, json!({"id":HOME,"owner_id":"1"}))
            }
            "GET" if path.ends_with("/roles") => {
                ScriptedResponse::json(200, json!([{"id":HOME,"permissions":"1024"}]))
            }
            "GET" if path.contains("/channels/") => {
                let channel = path.rsplit('/').next().unwrap();
                ScriptedResponse::json(
                    200,
                    json!({"id":channel,"guild_id":HOME,"type":0,"permission_overwrites":[]}),
                )
            }
            "GET" if path.contains("scheduled-events") => ScriptedResponse::json(
                200,
                json!({"id":EVENT,"guild_id":HOME,"status":1}),
            ),
            "GET" => ScriptedResponse::json(200, json!({"id":"1111"})),
            "PUT" => ScriptedResponse::status(200),
            _ if path.ends_with("/callback") => {
                if acknowledged.lock().unwrap().insert(path.to_owned()) {
                    ScriptedResponse::status(204).delayed(world.lock().unwrap().slow_acks)
                } else {
                    ScriptedResponse::json(
                        400,
                        json!({"code":40060,"message":"Interaction has already been acknowledged."}),
                    )
                }
            }
            _ => {
                let reply = world.lock().unwrap().reply.take();
                reply.unwrap_or_else(|| ScriptedResponse::json(200, json!({"id":"99"})))
            }
        }
    })
    .await
}

const CHANGED: &str = "declined";
const SAVED: &str = "RSVP saved: going";
const ROUTED: &str = "On it - head to <#10>.";
const CHOOSE_AGAIN: &str = "Please open the menu and try again.";
const CUT_OFF: &str =
    "I couldn't save your choice because the connection changed. Please choose again.";
const REPLIES: [&str; 5] = [SAVED, ROUTED, CHOOSE_AGAIN, CUT_OFF, CHANGED];

/// The requests that answer a press, with its ID.
fn answering(rest: &MockRest) -> Vec<(u64, RestRequest)> {
    let requests = rest.requests().into_iter();
    requests
        .filter_map(|request| {
            let (_, token) = request.path.split_once("mock-")?;
            let id = token.split(['-', '/']).nth(1).unwrap().parse().unwrap();
            Some((id, request))
        })
        .collect()
}

/// What the member of each press saw: the number of acknowledgements, and every
/// final reply.
fn answers(rest: &MockRest) -> BTreeMap<u64, (usize, Vec<&'static str>)> {
    let mut answers = BTreeMap::<u64, (usize, Vec<&'static str>)>::new();
    for (id, request) in answering(rest) {
        let answer = answers.entry(id).or_default();
        let body = String::from_utf8(request.body).unwrap();
        if request.path.ends_with("/callback") {
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["type"], 5, "a deferred reply");
            answer.0 += 1;
        } else {
            assert_eq!(request.method, "PATCH");
            let reply = REPLIES.iter().find(|reply| body.contains(**reply));
            answer.1.push(*reply.unwrap_or_else(|| panic!("{body}")));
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

/// The lane belongs to a bot token. All tests share the table of lanes, so each has a token
/// of its own.
fn lane_token(db: &TestDb, discord: &Discord) -> String {
    format!("{}-{}", db.schema, discord.see(|world| world.crashes))
}

fn send_lane(db: &TestDb, discord: &Discord) -> PgSendAdmission {
    PgSendAdmission::new(db.pool.clone(), &lane_token(db, discord)).unwrap()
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
        let executor = || {
            let origin = Some(rest.origin());
            if !discord.see(|world| world.one_lane) {
                return ActionExecutor::with_proxy(TOKEN.into(), origin).unwrap();
            }
            let lane = Arc::new(send_lane(db, discord));
            ActionExecutor::with_admission(lane_token(db, discord), origin, lane).unwrap()
        };
        let interactions = Arc::new(InteractionRuntime::with_router(
            InteractionRouter::new(gates),
            db.pool.clone(),
            executor(),
            0,
            ClassifierConfig::default(),
        ));
        let settings = [
            ("DISCORD_GUILD_ID", HOME),
            ("TWO_ONBOARDING_MODE", "session"),
            ("TWO_ONBOARDING_DRY_RUN", "0"),
            ("DISCORD_LANDING_CHANNEL_IDS", "12"),
            ("DISCORD_GOODBYE_CHANNEL_IDS", "13"),
            ("DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID", "10"),
            ("DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID", "11"),
        ];
        let onboarding = OnboardingRuntime::new(
            db.pool.clone(),
            executor(),
            &settings
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into(),
            HOME_ID,
            999,
        )
        .unwrap();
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
            Some(Arc::new(onboarding)),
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

/// A clock moved by this in [`until_by_hand`] goes slower than a real one, and the busier
/// the machine is, the slower.
const STEP: Duration = Duration::from_millis(3);

/// As above while the clock stands still, but for `step` every few milliseconds.
async fn until_by_hand(what: &str, step: Duration, mut done: impl AsyncFnMut() -> bool) {
    let started = std::time::Instant::now();
    while !done().await {
        assert!(started.elapsed().as_secs() < 60, "timed out: {what}");
        let pause = || std::thread::sleep(Duration::from_millis(5));
        tokio::task::spawn_blocking(pause).await.unwrap();
        tokio::time::advance(step).await;
    }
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
        let discord = Discord::new().await;
        let rest = rest(Arc::clone(&discord.world)).await;
        let memory = Memory::cold(&db);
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

    /// Take back what was pressed while the bot was down, and with RESUMED.
    fn only_these_presses(&self) {
        self.discord.change(|world| {
            world.sessions[0].retain(|packet| packet["t"] != "INTERACTION_CREATE");
            world.offered_at.clear();
            world.press_with_resumed = false;
        });
    }

    /// The saved RSVPs, by press, and how often each was recorded.
    async fn rsvps(&self) -> BTreeMap<u64, i64> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT user_id, (SELECT count(*) FROM announcements_audit_log WHERE actor_id = user_id)
             FROM event_rsvps",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(user, writes)| (user.parse::<u64>().unwrap() - 10_000, writes))
            .collect()
    }

    async fn start(&self, memory: &Memory) -> Bot {
        Bot::start(&self.db, &self.discord, &self.rest, memory).await
    }

    async fn answered(&self, ids: RangeInclusive<u64>) {
        until(&format!("final replies for {ids:?}"), || {
            let answers = answers(&self.rest);
            let mut ids = ids.clone();
            ids.all(|id| answers.get(&id).is_some_and(|answer| !answer.1.is_empty()))
        })
        .await;
    }

    async fn acknowledged(&self, id: u64) {
        until(&format!("the acknowledgement of {id}"), || {
            answers(&self.rest).contains_key(&id)
        })
        .await;
    }

    /// Each press got one acknowledgement in time and one final reply, and changed
    /// its member's RSVP once, in the order Discord sent them. A later process got
    /// the presses in `again` once more, and Discord refused to acknowledge those
    /// twice. The choices ended as given.
    async fn each_press_once(&self, again: RangeInclusive<u64>, choices: &[(u64, Choice)]) {
        let mut ids: Vec<u64> = self
            .discord
            .see(|world| world.offered_at.keys().copied().collect());
        ids.retain(|id| choices.iter().all(|(choice, _)| choice != id));
        let mut expected: BTreeMap<_, _> = ids
            .iter()
            .map(|id| {
                let acknowledged = 1 + usize::from(again.contains(id));
                (*id, (acknowledged, vec![SAVED]))
            })
            .collect();
        let mut routed = Vec::new();
        for (id, choice) in choices {
            let (acknowledged, reply) = match choice {
                Choice::Routed => (1, Some(ROUTED)),
                Choice::AskedAgain => (2, Some(CHOOSE_AGAIN)),
                Choice::CutOff => (1, Some(CUT_OFF)),
                Choice::Cancelled => (1, None),
            };
            let reply = reply.into_iter().collect();
            expected.insert(*id, (acknowledged, reply));
            if *choice == Choice::Routed {
                routed.push(member(*id));
            }
        }
        // Old ones give way to new ones, so they can still be on their way.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while answers(&self.rest) != expected && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(answers(&self.rest), expected);
        let actors: Vec<String> =
            sqlx::query_scalar("SELECT actor_id FROM announcements_audit_log ORDER BY created_at")
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
        // Each once, and in order within a session. New ones may overtake old ones.
        let mut once = actors.clone();
        once.sort_by_key(|actor| actor.parse::<u64>().unwrap());
        assert_eq!(once, ids.iter().copied().map(member).collect::<Vec<_>>());
        let mut left = ids;
        for session in self.discord.see(|world| world.sessions.clone()) {
            let ids = session.iter().filter_map(|p| p["d"]["id"].as_str());
            let ids: Vec<u64> = ids.filter_map(|id| id.parse().ok()).collect();
            let on_it = |id: &u64| ids.contains(id);
            let (pressed, rest) = left.into_iter().partition::<Vec<_>, _>(on_it);
            left = rest;
            let pressed: Vec<_> = pressed.into_iter().map(member).collect();
            let order: Vec<_> = actors.iter().filter(|a| pressed.contains(*a)).collect();
            assert_eq!(order, pressed.iter().collect::<Vec<_>>());
        }
        assert_eq!(
            self.recorded().await,
            routed,
            "each routed choice is recorded once"
        );
        self.acknowledged_in_time();
    }

    /// The members of the recorded choices.
    async fn recorded(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT member_id FROM events WHERE event_type = $1 ORDER BY member_id")
            .bind(EVENT_CHANNEL_ROUTED)
            .fetch_all(&self.db.pool)
            .await
            .unwrap()
    }

    /// Discord drops a press that is not acknowledged within three seconds.
    fn acknowledged_in_time(&self) {
        self.discord.see(|world| {
            let mut seen = std::collections::HashSet::new();
            for (id, request) in answering(&self.rest) {
                if request.path.ends_with("/callback") && seen.insert(id) {
                    let offered = world.offered_at[&id].max(world.opened_at[1]);
                    let waited = request.received_at.saturating_duration_since(offered);
                    assert!(waited < Duration::from_secs(3), "{id} waited {waited:?}");
                }
            }
        });
    }

    async fn finished_choices(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM gateway_onboarding_jobs WHERE state IN ('completed', 'interrupted')",
        )
        .fetch_one(&self.db.pool)
        .await
        .unwrap()
    }

    /// The bot has finished with this many choices.
    async fn choices_finished(&self, count: i64) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.finished_choices().await < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the choices finish");
    }

    /// Discord replays one choice and does not say yet that the session is resumed. So
    /// the bot works on the choice before it can open the new session.
    async fn start_with_one_choice(&self, memory: &Memory) -> Bot {
        self.only_these_presses();
        self.discord.change(|world| {
            world.one_lane = true;
            world.resumed_later = true;
            world.choose(0, CHOICE);
        });
        self.start(memory).await
    }

    /// The bot has opened the new session, and gets events from it.
    async fn switched(&self) {
        until("the new session", || self.discord.switched()).await;
    }

    async fn resumed_and_switched(&self) {
        self.discord
            .change(|world| world.push(0, "RESUMED", json!({})));
        self.switched().await;
    }

    /// The start reads its checkpoint, and then every save waits for as long as
    /// the transaction is open.
    async fn start_with_saves_held(&self, memory: &Memory) -> (Bot, Transaction) {
        self.discord.change(|world| world.hesitates = true);
        let bot = self.start(memory).await;
        until("RESUME", || self.discord.see(|world| world.asked)).await;
        let mut hold = self.db.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM gateway_sessions FOR UPDATE")
            .execute(&mut *hold)
            .await
            .unwrap();
        self.discord.change(|world| world.hesitates = false);
        until("RESUMED", || {
            self.discord.see(|world| world.opened.len() == 2)
        })
        .await;
        (bot, hold)
    }

    /// As above. Once those saves go on, the writer gets as far as the buffered
    /// presses, and then stands still for as long as the second transaction is open.
    async fn start_with_a_stuck_writer(&self, memory: &Memory) -> (Bot, [Transaction; 2]) {
        let stuck = "CREATE FUNCTION stuck_save() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                IF NEW.session_id = 'session-0' AND NEW.seq > 11 THEN
                    PERFORM pg_advisory_xact_lock(3644);
                END IF;
                RETURN NEW; END $$;
            CREATE TRIGGER stuck_save BEFORE UPDATE ON gateway_sessions
                FOR EACH ROW EXECUTE FUNCTION stuck_save();";
        sqlx::raw_sql(stuck).execute(&self.db.pool).await.unwrap();
        let (bot, hold) = self.start_with_saves_held(memory).await;
        let mut stuck = self.db.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3644)")
            .execute(&mut *stuck)
            .await
            .unwrap();
        (bot, [hold, stuck])
    }

    /// The bot reads an RSVP and a choice on the new session past a full queue, and
    /// that session is not saved until `until_saved` after they were made. `just_before`
    /// runs right before that. The clock stands still from the presses on, and only the
    /// test moves it. So a busy machine takes nothing from the time a press has.
    async fn presses_wait_for_the_new_session(
        &self,
        memory: &Memory,
        until_saved: Duration,
        just_before: impl AsyncFnOnce(),
    ) -> (Bot, tokio::time::Instant) {
        let stuck = "CREATE FUNCTION stuck_ready() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                IF NEW.session_id = 'session-1' THEN
                    PERFORM pg_advisory_xact_lock(3645);
                END IF;
                RETURN NEW; END $$;
            CREATE TRIGGER stuck_ready BEFORE INSERT OR UPDATE ON gateway_sessions
                FOR EACH ROW EXECUTE FUNCTION stuck_ready();";
        sqlx::raw_sql(stuck).execute(&self.db.pool).await.unwrap();
        let mut hold = self.db.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3645)")
            .execute(&mut *hold)
            .await
            .unwrap();
        self.discord.change(|world| world.resumed_later = true);
        let bot = self.start(memory).await;
        until("RESUME", || {
            self.discord.see(|world| world.opened.len() == 2)
        })
        .await;
        // The clock jumps, and no call to Discord may be on its way then.
        let earlier: Vec<u64> = self
            .discord
            .see(|world| world.offered_at.keys().copied().collect());
        until("the earlier presses are answered", || {
            let answers = answers(&self.rest);
            let answered = |id: &u64| answers.get(id).is_some_and(|answer| !answer.1.is_empty());
            earlier.iter().all(answered)
        })
        .await;
        self.resumed_and_switched().await;
        tokio::time::pause();
        let made = tokio::time::Instant::now();
        let last = self.discord.send_all(1, |world| {
            for id in 0..2 * crate::dispatch::DISPATCH_BACKLOG as u64 {
                world.say(1, 2_000 + id);
            }
            world.press(1, 302..=302);
            world.choose(1, 312);
        });
        until_by_hand("the bot has read them", Duration::ZERO, async || {
            self.discord.read(last).is_some()
        })
        .await;
        let rest = Duration::from_millis(100);
        tokio::time::advance(until_saved - rest).await;
        just_before().await;
        assert!(!answers(&self.rest).contains_key(&302), "a crash loses it");
        assert!(!answers(&self.rest).contains_key(&312), "a crash loses it");
        tokio::time::advance(rest).await;
        hold.rollback().await.unwrap();
        (bot, made)
    }

    /// The RSVP from press `id` cannot finish, nor any after it, for as long as
    /// this transaction is open.
    async fn hold_rsvp(&self, id: u64) -> Transaction {
        let mut hold = self.db.pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO event_rsvps (guild_id, event_id, user_id, status, responded_at)
             VALUES ($1, $2, $3, 'going', now())",
        )
        .bind(HOME)
        .bind(EVENT)
        .bind(member(id))
        .execute(&mut *hold)
        .await
        .unwrap();
        hold
    }

    /// The process dies, and what it still ran in the database dies with it.
    async fn crash<const N: usize>(&self, bot: Bot, holds: [Transaction; N]) {
        bot.runner.abort();
        let _ = bot.runner.await;
        self.discord.change(|world| world.crashes += 1);
        for mut hold in holds {
            let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *hold)
                .await
                .unwrap();
            sqlx::query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pg_blocking_pids(pid) @> ARRAY[$1]",
            )
            .bind(holder)
            .execute(&self.db.admin)
            .await
            .unwrap();
            hold.rollback().await.unwrap();
        }
    }

    /// Keep every checkpoint that is saved from now on.
    async fn log_checkpoints(&self) {
        let log =
            "CREATE TABLE checkpoint_log (id serial, session_id text, seq bigint, trust text);
            CREATE FUNCTION log_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                INSERT INTO checkpoint_log (session_id, seq, trust)
                VALUES (NEW.session_id, NEW.seq, NEW.verified_checkpoint);
                RETURN NEW; END $$;
            CREATE TRIGGER log_checkpoint AFTER INSERT OR UPDATE ON gateway_sessions
                FOR EACH ROW EXECUTE FUNCTION log_checkpoint();";
        sqlx::raw_sql(log).execute(&self.db.pool).await.unwrap();
    }

    /// Compare the messages and joins on offer with the database. What is there is
    /// there once and in order, and no checkpoint from past a lost event claims
    /// that nothing is missing. Returns the members whose event is lost.
    async fn lost(&self) -> Vec<String> {
        let offered: Vec<(String, u64, String)> = self.discord.see(|world| {
            let sessions = world.sessions.iter().enumerate();
            sessions
                .flat_map(|(session, log)| {
                    log.iter().filter_map(move |packet| {
                        let user = match packet["t"].as_str().unwrap() {
                            "MESSAGE_CREATE" => &packet["d"]["author"]["id"],
                            "GUILD_MEMBER_ADD" => &packet["d"]["user"]["id"],
                            _ => return None,
                        };
                        let sequence = packet["s"].as_u64().unwrap();
                        let user = user.as_str().unwrap().to_owned();
                        Some((format!("session-{session}"), sequence, user))
                    })
                })
                .collect()
        });
        let recorded: Vec<String> = sqlx::query_scalar(
            "SELECT member_id FROM events WHERE event_type IN ('first_message', 'member_join')
             ORDER BY id",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap();
        let checkpoints: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT session_id, seq, COALESCE(trust, '') FROM checkpoint_log ORDER BY id",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap();
        let (kept, lost): (Vec<_>, Vec<_>) = offered
            .into_iter()
            .partition(|(_, _, user)| recorded.contains(user));
        let kept: Vec<_> = kept.into_iter().map(|(_, _, user)| user).collect();
        assert_eq!(recorded, kept, "once each, in the order sent");
        for (session, sequence, user) in &lost {
            for (saved, at, trust) in &checkpoints {
                let passed = saved == session && *at as u64 >= *sequence;
                assert!(
                    !passed || trust.ends_with(" gap"),
                    "{trust:?} hides that {user} at {sequence} is lost"
                );
            }
        }
        lost.into_iter().map(|(_, _, user)| user).collect()
    }

    async fn saved_sequence(&self) -> i64 {
        sqlx::query_scalar("SELECT seq FROM gateway_sessions")
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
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
        assert_eq!(self.saved_sequence().await, 2, "nothing is saved yet");
    }

    /// The bot recovers and answers fresh presses, and [`CHOICE`] ended as given.
    async fn finish(
        self,
        bot: Bot,
        memory: &Memory,
        again: RangeInclusive<u64>,
        choice: Choice,
        name: &str,
    ) {
        let choices = [(CHOICE, choice)];
        self.finish_with(bot, memory, again, &choices, name).await;
    }

    async fn finish_with(
        self,
        bot: Bot,
        memory: &Memory,
        again: RangeInclusive<u64>,
        choices: &[(u64, Choice)],
        name: &str,
    ) {
        memory.recovered().await;
        wait_connected(&bot.state).await;
        let fresh = self.discord.press_fresh();
        self.answered(FRESH).await;
        let mut choices = choices.to_vec();
        if let Some(id) = fresh {
            self.answered(id..=id).await;
            choices.push((id, Choice::Routed));
        }
        self.choices_finished(choices.len() as i64).await;
        self.trace(name).await;
        self.each_press_once(again, &choices).await;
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
    async fn trace(&self, name: &str) {
        let choices: Vec<(i64, String)> =
            sqlx::query_as("SELECT seq, state FROM gateway_onboarding_jobs ORDER BY id")
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
        eprintln!("TRACE {name} saved choices={choices:?}");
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
            let requests = answering(&self.rest);
            let (acknowledged, replied): (Vec<_>, Vec<_>) = requests
                .iter()
                .map(|(id, request)| (request, (*id, since(request.received_at))))
                .partition(|(request, _)| request.path.ends_with("/callback"));
            let [acknowledged, replied] = [acknowledged, replied]
                .map(|requests| requests.into_iter().map(|(_, at)| at).collect::<Vec<_>>());
            eprintln!(
                "TRACE {name} ms after RESUME: opened={:?} acknowledged={acknowledged:?} replied={replied:?}",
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
    assert_eq!(down.discord.identifies(), 2, "one new session");
    down.finish(bot, &memory, 0..=0, Choice::Routed, "cold")
        .await;
}

/// The control: nothing asks for a new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presses_that_arrive_with_a_warm_resume_are_answered_once() {
    let down = Down::new().await;
    let memory = down.memory.clone();
    let bot = down.start(&memory).await;
    down.answered(BUFFERED).await;
    assert_eq!(down.discord.identifies(), 1, "the session is kept");
    down.finish(bot, &memory, 0..=0, Choice::Routed, "warm")
        .await;
}

/// The bot is still working on a choice when it opens the new session, or, with
/// a warm cache, while it keeps the old one. A lost connection ends that work. The
/// bot works on two choices at a time, so then both have to be slow: it is right to
/// finish the other one before the connection ends.
async fn a_choice_takes_long(warm: bool, lost: bool, name: &str) {
    let down = Down::new().await;
    let slow = &[SLOW_CHOICE, CHOICE][..1 + usize::from(lost)];
    down.discord.change(|world| {
        world.slow_choices = slow.to_vec();
        world.choose(0, SLOW_CHOICE);
    });
    let memory = if warm {
        down.memory.clone()
    } else {
        Memory::cold(&down.db)
    };
    let bot = down.start(&memory).await;
    // The first one must not be finished before the bot gets to the second.
    tokio::time::pause();
    until_by_hand("the bot starts on each slow choice", STEP, async || {
        let requests = down.rest.requests();
        slow.iter().all(|id| {
            let asked = member(*id);
            requests
                .iter()
                .any(|request| request.path.ends_with(&asked))
        })
    })
    .await;
    if !warm {
        until_by_hand("the new session", STEP, async || down.discord.switched()).await;
    }
    let answers = answers(&down.rest);
    for id in slow {
        assert_eq!(answers[id], (1, vec![]), "still at work on {id}");
    }
    if lost {
        down.discord
            .change(|world| world.end = Some(End::Reconnect));
    }
    tokio::time::resume();
    let end = if lost { Choice::CutOff } else { Choice::Routed };
    let choices = [(SLOW_CHOICE, end), (CHOICE, end)];
    down.finish_with(bot, &memory, 0..=0, &choices, name).await;
}

#[tokio::test]
async fn a_slow_choice_outlives_the_switch_to_a_new_session() {
    a_choice_takes_long(false, false, "slow choice, cold").await;
}

#[tokio::test]
async fn a_slow_choice_completes_on_a_warm_resume() {
    a_choice_takes_long(true, false, "slow choice, warm").await;
}

#[tokio::test]
async fn a_connection_lost_after_the_switch_cancels_waiting_choices() {
    a_choice_takes_long(false, true, "slow choice, cold, lost").await;
}

#[tokio::test]
async fn a_connection_lost_after_a_warm_resume_cancels_waiting_choices() {
    a_choice_takes_long(true, true, "slow choice, warm, lost").await;
}

/// The bot has recorded a choice, and only its answer is left. That has to wait for the
/// send lane, and still does when the bot opens the new session (#3712).
async fn an_answer_waits_for_the_lane(lost: bool, name: &str) {
    let down = Down::alone().await;
    let busy = "CREATE FUNCTION lane_busy() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
            UPDATE public.discord_send_admission SET hold_until_ms = 9e15;
            RETURN NEW; END $$;
        CREATE TRIGGER lane_busy AFTER INSERT ON events FOR EACH ROW
            WHEN (NEW.event_type = 'channel_routed') EXECUTE FUNCTION lane_busy();";
    sqlx::raw_sql(busy).execute(&down.db.pool).await.unwrap();
    let memory = Memory::cold(&down.db);
    let bot = down.start_with_one_choice(&memory).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while down.recorded().await != [member(CHOICE)] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the choice is recorded");
    assert_eq!(down.discord.identifies(), 1, "before the switch");
    down.resumed_and_switched().await;
    memory.recovered().await;
    assert_eq!(answers(&down.rest)[&CHOICE], (1, vec![]), "still waits");
    if lost {
        down.discord
            .change(|world| world.end = Some(End::Reconnect));
        down.choices_finished(1).await;
    }
    let free = "DROP TRIGGER lane_busy ON events;
        UPDATE public.discord_send_admission SET hold_until_ms = 0;";
    sqlx::raw_sql(free).execute(&down.db.pool).await.unwrap();
    let end = if lost {
        Choice::Cancelled
    } else {
        Choice::Routed
    };
    down.finish(bot, &memory, 0..=0, end, name).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_waits_for_the_lane_outlives_the_switch() {
    an_answer_waits_for_the_lane(false, "waits for the lane").await;
}

/// The member gets no answer, so the record goes too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_lost_after_the_switch_ends_an_answer_that_waits_for_the_lane() {
    an_answer_waits_for_the_lane(true, "waits for the lane, lost").await;
}

/// The answer to a choice is on its way to Discord, and has the lane, when the bot
/// opens the new session.
async fn an_answer_on_its_way(reply: ScriptedResponse) -> (Down, Memory, Bot) {
    let down = Down::new().await;
    down.discord
        .change(|world| world.reply = Some(reply.delayed(SLOW)));
    let memory = Memory::cold(&down.db);
    let bot = down.start_with_one_choice(&memory).await;
    down.answered(CHOICE..=CHOICE).await;
    assert_eq!(down.discord.identifies(), 1, "before the switch");
    down.resumed_and_switched().await;
    let lane = send_lane(&down.db, &down.discord).admit().await;
    assert!(lane.is_err(), "the answer still has the lane");
    (down, memory, bot)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_on_its_way_outlives_the_switch() {
    let (down, memory, bot) =
        an_answer_on_its_way(ScriptedResponse::json(200, json!({"id":"99"}))).await;
    // Until then a fresh press gets no turn on the lane.
    down.choices_finished(1).await;
    down.finish(bot, &memory, 0..=0, Choice::Routed, "on its way")
        .await;
}

/// The same as without a switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_fails_after_the_switch_stops_the_bot() {
    let (down, _memory, bot) = an_answer_on_its_way(ScriptedResponse::status(500)).await;
    let stopped = tokio::time::timeout(Duration::from_secs(20), bot.runner)
        .await
        .expect("the bot stops");
    let cause = stopped.unwrap().unwrap_err().to_string();
    assert!(
        cause.contains("onboarding worker failed (discord)"),
        "{cause}"
    );
    down.close().await;
}

/// The lost connection has ended the choice, so its answer is no longer needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_fails_after_a_lost_connection_ends_only_its_choice() {
    let (down, memory, bot) = an_answer_on_its_way(ScriptedResponse::status(500)).await;
    down.discord
        .change(|world| world.end = Some(End::Reconnect));
    down.choices_finished(1).await;
    memory.recovered().await;
    wait_connected(&bot.state).await;
    bot.stop().await;
    down.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_save_delays_neither_the_answers_nor_changes_the_order() {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.answered_before_the_save().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(down.discord.identifies(), 1, "the save is still pending");
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.finish(bot, &memory, 0..=0, Choice::Routed, "slow save")
        .await;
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
    let (bot, hold) = down.start_with_saves_held(&Memory::cold(&down.db)).await;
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
    down.finish(bot, &memory, BUFFERED, Choice::AskedAgain, "failed save")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_save_saves_the_presses_it_answered() {
    let down = Down::alone().await;
    let (bot, hold) = down.start_with_saves_held(&Memory::cold(&down.db)).await;
    down.answered_before_the_save().await;
    bot.stop.send_replace(true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    hold.rollback().await.unwrap();
    bot.stop().await;
    down.saved(0).await;
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    down.finish(bot, &memory, 0..=0, Choice::Routed, "stop")
        .await;
}

/// The process dies with its answers sent and nothing saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_during_the_save_repeats_no_effect() {
    let down = Down::alone().await;
    let (bot, hold) = down.start_with_saves_held(&Memory::cold(&down.db)).await;
    down.answered_before_the_save().await;
    down.crash(bot, [hold]).await;
    assert_eq!(down.db.store.load().await.unwrap().unwrap().sequence, 2);
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    down.finish(bot, &memory, 101..=205, Choice::AskedAgain, "crash")
        .await;
}

/// The process dies while the writer stands still before the end of the old session.
/// The next one resumes that session, so nobody replays what came with the new one.
/// A press there that waited behind a full queue has no acknowledgement, and Discord
/// tells its member so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_before_the_new_session_is_saved_abandons_no_acknowledged_press() {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let unfinished = down.hold_rsvp(302).await;
    let (bot, [hold, stuck]) = down.start_with_a_stuck_writer(&memory).await;
    let crowd = 2 * crate::dispatch::DISPATCH_BACKLOG as u64;
    down.discord.change(|world| {
        for id in 0..crowd {
            world.say(0, 1_000 + id);
        }
        world.press(0, 301..=301);
        world.choose(0, 311);
    });
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.discord.change(|world| {
        for id in 0..crowd {
            world.say(1, 2_000 + id);
        }
        world.press(1, 302..=302);
        world.choose(1, 312);
    });
    // Discord takes no acknowledgement after three seconds.
    tokio::time::sleep(Duration::from_secs(3)).await;
    down.answered(301..=301).await;
    assert_eq!(down.saved_sequence().await, 11, "the writer stands still");
    down.crash(bot, [stuck, unfinished]).await;
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    memory.recovered().await;
    down.discord.press_fresh();
    down.choices_finished(3).await;
    down.answered(FRESH).await;
    let fresh = *FRESH.start();
    assert_eq!(
        answers(&down.rest).split_off(&301),
        BTreeMap::from([
            (301, (2, vec![SAVED])),
            (311, (2, vec![CHOOSE_AGAIN])),
            (fresh, (1, vec![SAVED])),
            (FRESH_CHOICE, (1, vec![ROUTED])),
        ])
    );
    bot.stop().await;
    down.close().await;
}

/// The save is slow, and much more comes in behind a choice. The bot reads all of that in
/// one go, and still lets the acknowledgement go out first. On one thread nothing else
/// runs while it reads.
#[tokio::test]
async fn a_choice_is_acknowledged_while_the_bot_reads_on() {
    let down = Down::alone().await;
    down.only_these_presses();
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    let last = down.discord.send_all(0, |world| {
        world.choose(0, CHOICE);
        // As many as the bot reads past the full queue.
        world.idle(0, crate::dispatch::DISPATCH_READ_AHEAD);
    });
    until("the bot has read everything", || {
        down.discord.read(last).is_some()
    })
    .await;
    down.acknowledged(CHOICE).await;
    let (_, acknowledged) = answering(&down.rest).swap_remove(0);
    assert!(
        acknowledged.received_at < down.discord.read(last).unwrap(),
        "the acknowledgement waited until there was nothing more to read"
    );
    hold.rollback().await.unwrap();
    down.finish(bot, &memory, 0..=0, Choice::Routed, "reads on")
        .await;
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
            down.discord.change(|world| world.noise(0, 20));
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
    down.finish(bot, &memory, 0..=0, Choice::Routed, "steady input")
        .await;
}

/// Messages and joins, each of a member of its own, mixed with presses and menu
/// choices: before RESUMED, while the save waits, and on the new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_event_is_recorded_across_the_switch() {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    down.discord.change(|world| {
        world.say(0, 611);
        world.join(0, 621);
    });
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    until("the buffered presses are read", || {
        answers(&down.rest).contains_key(&CHOICE)
    })
    .await;
    down.discord.change(|world| {
        world.say(0, 612);
        world.press(0, 301..=301);
        world.join(0, 622);
        world.choose(0, 303);
        world.join(0, 623);
        world.say(0, 613);
        world.press(0, 302..=302);
    });
    until("the late presses are acknowledged", || {
        let answers = answers(&down.rest);
        (301..=303).all(|id| answers.contains_key(&id))
    })
    .await;
    hold.rollback().await.unwrap();
    memory.recovered().await;
    down.discord.change(|world| {
        world.say(1, 614);
        world.join(1, 624);
        world.press(1, 304..=304);
    });
    down.answered(LATE.start() + 3..=*LATE.end()).await;
    assert_eq!(down.lost().await, [""; 0]);
    let choices = [(CHOICE, Choice::Routed), (303, Choice::Routed)];
    down.finish_with(bot, &memory, 0..=0, &choices, "mixed")
        .await;
}

/// The dispatch queue has no room for the events in front of the press, and
/// nothing leaves it while the save waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_loses_nothing() {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.discord.change(|world| {
        for id in 0..crate::dispatch::DISPATCH_BACKLOG as u64 + 8 {
            world.say(0, 700 + id);
        }
        world.press(0, 301..=301);
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(down.saved_sequence().await, 2, "nothing is saved yet");
    hold.rollback().await.unwrap();
    down.answered(301..=301).await;
    memory.recovered().await;
    assert_eq!(down.lost().await, [""; 0]);
    down.finish(bot, &memory, 0..=0, Choice::Routed, "full queue")
        .await;
}

/// Discord has sent more, but none of it has reached the bot when RESUMED is
/// saved. A socket with nothing to read does not mean that all of it was read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_on_their_way_during_the_save_are_not_lost() {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.answered(BUFFERED).await;
    down.discord.change(|world| {
        world.in_transit = true;
        world.say(0, 616);
        world.press(0, 301..=301);
        world.join(0, 626);
    });
    hold.rollback().await.unwrap();
    while down.saved_sequence().await < 11 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Long enough for a bot that trusts the empty socket to leave.
    tokio::time::sleep(Duration::from_millis(200)).await;
    down.discord.change(|world| world.in_transit = false);
    down.answered(301..=301).await;
    memory.recovered().await;
    assert_eq!(down.lost().await, [""; 0]);
    down.finish(bot, &memory, 0..=0, Choice::Routed, "in transit")
        .await;
}

/// The writer stands still while more arrives than its queue takes. Presses behind
/// that are acknowledged all the same, before anything of it is saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_during_the_save_does_not_hold_up_a_press() {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.discord.change(|world| {
        for id in 0..2 * crate::dispatch::DISPATCH_BACKLOG as u64 {
            world.say(0, 1_000 + id);
        }
        world.press(0, 301..=301);
        world.join(0, 626);
    });
    down.acknowledged(301).await;
    assert_eq!(down.saved_sequence().await, 2, "nothing is saved yet");
    hold.rollback().await.unwrap();
    memory.recovered().await;
    down.saved(1).await;
    assert_eq!(down.lost().await, [""; 0]);
    down.finish(bot, &memory, 0..=0, Choice::Routed, "full queue, held")
        .await;
}

/// RESUMED is saved, and then the writer stands still behind a full queue. The bot
/// still reads the old session to its end, acknowledges the press there, and opens
/// the new one. A press there waits: a crash now would lose it. When the writer goes
/// on in time, nothing is missing and all is in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_stands_still_holds_up_neither_the_switch_nor_a_press() {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, [hold, stuck]) = down.start_with_a_stuck_writer(&memory).await;
    // More than the queue takes, but soon saved: the press must still be in time.
    let crowd = crate::dispatch::DISPATCH_BACKLOG as u64 + 16;
    down.discord.change(|world| {
        for id in 0..crowd {
            world.say(0, 1_000 + id);
        }
        world.press(0, 301..=301);
        world.join(0, 626);
    });
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.discord.change(|world| {
        for id in 0..16 {
            world.say(1, 2_000 + id);
        }
        world.press(1, 302..=302);
        world.join(1, 627);
    });
    down.acknowledged(301).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!answers(&down.rest).contains_key(&302), "a crash loses it");
    assert!(down.saved_sequence().await <= 11, "the writer stands still");
    stuck.rollback().await.unwrap();
    memory.recovered().await;
    down.saved(1).await;
    assert_eq!(down.lost().await, [""; 0]);
    down.finish(bot, &memory, 0..=0, Choice::Routed, "stuck writer")
        .await;
}

/// More is sent just as Discord marks the end of the old session. It lies right
/// behind the answer, and is not lost either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_behind_the_answer_are_not_lost() {
    events_behind_the_answer(0).await;
}

/// The same while the writer works through more than its queue takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_behind_the_answer_and_a_full_queue_are_not_lost() {
    events_behind_the_answer(crate::dispatch::DISPATCH_BACKLOG as u64 + 16).await;
}

async fn events_behind_the_answer(crowd: u64) {
    let down = Down::alone().await;
    down.log_checkpoints().await;
    let slow = "CREATE FUNCTION slow_save() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
            IF NEW.session_id = 'session-0' AND NEW.seq > 11 THEN PERFORM pg_sleep(0.01); END IF;
            RETURN NEW; END $$;
        CREATE TRIGGER slow_save BEFORE UPDATE ON gateway_sessions
            FOR EACH ROW EXECUTE FUNCTION slow_save();";
    sqlx::raw_sql(slow).execute(&down.db.pool).await.unwrap();
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.answered(BUFFERED).await;
    down.discord.change(|world| {
        world.behind_answer = true;
        for id in 0..crowd {
            world.say(0, 1_000 + id);
        }
    });
    hold.rollback().await.unwrap();
    until("the end of the old session", || {
        down.discord.identifies() == 2
    })
    .await;
    memory.recovered().await;
    down.saved(1).await;
    assert_eq!(down.lost().await, [""; 0]);
    down.finish(bot, &memory, 0..=0, Choice::Routed, "behind the answer")
        .await;
}

/// The first answer comes so late that the bot asks once more, after the time to
/// catch up. It skips what is not a press then, but it does not leave while a press
/// lies behind the second answer.
#[tokio::test]
async fn a_press_behind_a_late_answer_is_still_answered() {
    let down = Down::alone().await;
    let mark = crate::tracing_capture::global().mark();
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.answered(BUFFERED).await;
    down.discord.change(|world| {
        world.in_transit = true;
        world.say(0, 615);
    });
    // Only the test moves the clock, so a busy machine does not take the bot past the
    // time it has to look for presses.
    tokio::time::pause();
    let step = Duration::from_millis(1);
    let asked = || {
        down.discord
            .see(|world| world.heartbeats.last().map(|(_, at)| *at))
    };
    let before = asked();
    hold.rollback().await.unwrap();
    // The bot asks as soon as RESUMED is saved.
    until_by_hand("the first question", Duration::ZERO, async || {
        asked() > before
    })
    .await;
    let late = asked().unwrap() + crate::gateway::COLD_RESUME_CATCH_UP;
    // The clock jumps, and no call to Discord may be on its way then.
    until_by_hand("the choice", step, async || {
        down.finished_choices().await == 1
    })
    .await;
    tokio::time::advance(late - tokio::time::Instant::now()).await;
    down.discord.change(|world| {
        world.in_transit = false;
        world.behind_answer = true;
    });
    until_by_hand("the acknowledgement of 301", step, async || {
        answers(&down.rest).contains_key(&301)
    })
    .await;
    tokio::time::resume();
    memory.recovered().await;
    assert_eq!(down.lost().await, [615, 616, 626].map(member));
    assert!(mark.text().contains("skipped=3 unread=false"));
    down.finish(bot, &memory, 0..=0, Choice::Routed, "late answer")
        .await;
}

/// Members press on the old session, which leaves the bot with work, and then on the
/// new one. It dies `after` the last press. The new presses are done by then, as they
/// would be without the old ones: nobody is told "thinking" and then nothing.
async fn new_presses_outlive_a_crash(old: u64, stuck: bool) {
    for after in [500, 1_500, 3_500] {
        new_presses_outlive_this_crash(old, stuck, Duration::ZERO, after).await;
    }
}

/// `slow_acks`: the bot's calls share one lane, and Discord takes this long to accept an
/// acknowledgement.
async fn new_presses_outlive_this_crash(old: u64, stuck: bool, slow_acks: Duration, after: u64) {
    let after = Duration::from_millis(after);
    let down = Down::alone().await;
    down.only_these_presses();
    down.discord.change(|world| {
        world.one_lane = !slow_acks.is_zero();
        world.slow_acks = slow_acks;
    });
    // The first old press cannot finish, or nothing is in its way.
    let unfinished = down.hold_rsvp(if stuck { 301 } else { 999 }).await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    // Behind a slow lane the time is short, and a busy machine must not take it away.
    let slow = !slow_acks.is_zero();
    let pass = async |time: Duration| {
        let end = tokio::time::Instant::now() + time;
        if slow {
            let over = async || tokio::time::Instant::now() >= end;
            until_by_hand("the time is over", STEP, over).await;
        } else {
            tokio::time::sleep_until(end).await;
        }
    };
    if slow {
        tokio::time::pause();
    }
    down.discord.change(|world| {
        world.press(0, 301..=301);
        world.press(0, 311..=309 + old);
    });
    hold.rollback().await.unwrap();
    let switched = || down.discord.identifies() == 2;
    if slow {
        until_by_hand("the new session", STEP, async || switched()).await;
    } else {
        until("the new session", switched).await;
    }
    down.discord.change(|world| world.press(1, 302..=302));
    pass(Duration::from_millis(700)).await;
    down.discord.change(|world| world.press(1, 303..=303));
    pass(after).await;
    let case = format!("{old} old, stuck {stuck}, slow {slow_acks:?}, dies after {after:?}");
    let before = down.rsvps().await;
    if slow {
        tokio::time::resume();
    }
    down.crash(bot, [unfinished]).await;
    let kept = down.rsvps().await;
    eprintln!(
        "TRACE {case}: saved {before:?} answers {:?}",
        answers(&down.rest)
    );
    for id in [302, 303] {
        assert_eq!(kept.get(&id), Some(&1), "{case}: {id} is saved once");
        assert_eq!(answers(&down.rest)[&id], (1, vec![SAVED]), "{case}: {id}");
    }
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    memory.recovered().await;
    down.discord.change(|world| {
        let session = world.sessions.len() - 1;
        world.press(session, FRESH);
    });
    down.answered(FRESH).await;
    let saved = down.rsvps().await;
    assert!(
        saved.values().all(|writes| *writes == 1),
        "{case}: {saved:?}"
    );
    for id in [302, 303] {
        assert_eq!(answers(&down.rest)[&id].1, [SAVED], "{case}: {id}");
    }
    bot.stop().await;
    down.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_presses_outlive_a_crash_behind_one_old_press() {
    new_presses_outlive_a_crash(1, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_presses_outlive_a_crash_behind_six_old_presses() {
    new_presses_outlive_a_crash(6, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_presses_outlive_a_crash_behind_one_stuck_press() {
    new_presses_outlive_a_crash(1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_presses_outlive_a_crash_behind_six_old_presses_and_a_stuck_one() {
    new_presses_outlive_a_crash(6, true).await;
}

/// The old presses still wait for their acknowledgements when the new ones come. None of
/// them may take the lane from a new RSVP that is acknowledged and not saved.
#[tokio::test]
async fn new_presses_outlive_a_crash_with_a_slow_lane() {
    for old in [1, 6, 12] {
        new_presses_outlive_this_crash(old, false, Duration::from_millis(150), 900).await;
    }
}

/// The bot's calls share one lane, and Discord is slow. Old presses that still wait for
/// their acknowledgement let new ones go first, and still get theirs in time.
#[tokio::test]
async fn a_new_press_goes_before_old_acknowledgements() {
    let down = Down::alone().await;
    down.only_these_presses();
    down.discord.change(|world| {
        world.one_lane = true;
        world.slow_acks = Duration::from_millis(150);
    });
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    // A busy machine must not make a press late.
    tokio::time::pause();
    down.discord.change(|world| world.press(0, 311..=315));
    hold.rollback().await.unwrap();
    until_by_hand("the new session", STEP, async || {
        down.discord.identifies() == 2
    })
    .await;
    // Together they keep the bot busy for more than a second.
    down.discord.change(|world| world.press(1, 302..=303));
    until_by_hand("every final reply", STEP, async || {
        let answers = answers(&down.rest);
        let mut ids = (302..=303).chain(311..=315);
        ids.all(|id| answers.get(&id).is_some_and(|answer| !answer.1.is_empty()))
    })
    .await;
    tokio::time::resume();
    down.acknowledged_in_time();
    let pressed = down.discord.see(|world| world.offered_at[&302]);
    let sent = answering(&down.rest);
    let is_ack = |request: &RestRequest| request.path.ends_with("/callback");
    let (_, reply) = sent
        .iter()
        .find(|(id, r)| *id == 303 && !is_ack(r))
        .unwrap();
    let between = sent.iter().filter(|(id, request)| {
        *id > 303
            && is_ack(request)
            && request.received_at > pressed
            && request.received_at < reply.received_at
    });
    // One can already be on its way when the new ones arrive.
    assert!(between.count() <= 1);
    bot.stop().await;
    down.close().await;
}

/// One member answers on the old session and changes the answer on the new one. The
/// old answer must not come second, however many old presses are in front of it, and
/// the new one is not acknowledged while a crash could still lose it to the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_answer_stays_the_last_one_across_the_switch() {
    let down = Down::alone().await;
    down.only_these_presses();
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.discord.change(|world| {
        world.press(0, 311..=315);
        world.answer(0, 301, 301, "going");
    });
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.discord.change(|world| {
        world.answer(1, 302, 301, "declined");
        world.press(1, 303..=303);
    });
    until("every press is answered", || {
        let answers = answers(&down.rest);
        let ids = (301..=303).chain(311..=315);
        ids.into_iter()
            .all(|id| answers.get(&id).is_some_and(|answer| !answer.1.is_empty()))
    })
    .await;
    down.acknowledged_in_time();
    let status: String = sqlx::query_scalar("SELECT status FROM event_rsvps WHERE user_id = $1")
        .bind(member(301))
        .fetch_one(&down.db.pool)
        .await
        .unwrap();
    assert_eq!(status, "declined");
    let audit: Vec<(String, String)> =
        sqlx::query_as("SELECT actor_id, outcome FROM announcements_audit_log ORDER BY created_at")
            .fetch_all(&down.db.pool)
            .await
            .unwrap();
    assert_eq!(audit.len(), 8, "{audit:?}");
    let changes: Vec<_> = audit
        .iter()
        .filter(|(actor, _)| *actor == member(301))
        .map(|(_, outcome)| outcome.as_str())
        .collect();
    assert_eq!(changes, ["going", "declined"]);
    bot.stop().await;
    down.close().await;
}

/// The old answer cannot be saved, so the change cannot either. Discord tells the member
/// that it failed. Other members do not notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_answer_behind_a_stuck_one_is_not_acknowledged() {
    let down = Down::alone().await;
    down.only_these_presses();
    let unfinished = down.hold_rsvp(301).await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.discord.change(|world| world.press(0, 301..=301));
    hold.rollback().await.unwrap();
    until("the new session", || down.discord.identifies() == 2).await;
    down.discord.change(|world| {
        world.answer(1, 302, 301, "declined");
        world.press(1, 303..=303);
    });
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    assert_eq!(answers(&down.rest)[&303], (1, vec![SAVED]));
    // 302 has expired. A retry must still wait for 301, even though 302 is done.
    down.discord.change(|world| {
        world.answer(1, 304, 301, "declined");
        world.press(1, 305..=305);
    });
    down.answered(305..=305).await;
    assert!(!answers(&down.rest).contains_key(&304));
    unfinished.rollback().await.unwrap();
    down.answered(301..=301).await;
    down.answered(304..=304).await;
    down.discord.change(|world| world.press(1, FRESH));
    down.answered(FRESH).await;
    assert_eq!(answers(&down.rest).get(&302), None);
    let status: String = sqlx::query_scalar("SELECT status FROM event_rsvps WHERE user_id = $1")
        .bind(member(301))
        .fetch_one(&down.db.pool)
        .await
        .unwrap();
    assert_eq!(status, "declined");
    let mut saved = down.rsvps().await;
    assert_eq!(saved.remove(&301), Some(2));
    assert!(saved.values().all(|writes| *writes == 1), "{saved:?}");
    bot.stop().await;
    down.close().await;
}

/// The new session is saved 2.6 seconds after the presses, and Discord takes 0.6 more
/// to answer. It got both acknowledgements in time, so both presses count.
#[tokio::test]
async fn a_press_that_waited_long_is_still_acknowledged() {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let (bot, made) = down
        .presses_wait_for_the_new_session(&memory, Duration::from_millis(2_600), async || {
            down.discord
                .change(|world| world.slow_acks = Duration::from_millis(600));
        })
        .await;
    until_by_hand("both acknowledgements", Duration::ZERO, async || {
        let answers = answers(&down.rest);
        [302, 312].iter().all(|id| answers.contains_key(id))
    })
    .await;
    tokio::time::resume();
    down.answered(302..=302).await;
    down.answered(312..=312).await;
    assert!(made.elapsed() > Duration::from_secs(3), "Discord was slow");
    down.discord
        .change(|world| world.slow_acks = Duration::ZERO);
    let choices = [CHOICE, 312].map(|id| (id, Choice::Routed));
    down.finish_with(bot, &memory, 0..=0, &choices, "waited long")
        .await;
}

/// As above, but the send lane is busy when the wait ends. A press gets it as long
/// as Discord still takes an acknowledgement, and after that none is sent.
#[tokio::test]
async fn a_press_that_waited_uses_the_lane_only_until_discord_forgets_it() {
    for (free_at, sent) in [(2_700, true), (3_300, false)] {
        let down = Down::alone().await;
        // Nothing else may be in the lane, now that no time passes for it to finish.
        down.only_these_presses();
        down.discord.change(|world| world.one_lane = true);
        let memory = Memory::cold(&down.db);
        let lane = send_lane(&down.db, &down.discord);
        let mut held = None;
        let (bot, made) = down
            .presses_wait_for_the_new_session(&memory, Duration::from_millis(2_500), async || {
                held = Some(lane.admit().await.expect("a free lane"));
            })
            .await;
        tokio::time::advance(Duration::from_millis(free_at) - made.elapsed()).await;
        held.unwrap()
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();
        let callbacks = || {
            answering(&down.rest)
                .into_iter()
                .filter(|(id, request)| {
                    [302, 312].contains(id) && request.path.ends_with("/callback")
                })
                .map(|(id, _)| id)
                .collect::<std::collections::BTreeSet<_>>()
        };
        if sent {
            // The bot asks for the lane again and again, so the clock has to go on.
            let step = Duration::from_millis(1);
            until_by_hand("both acknowledgements", step, async || {
                callbacks().len() == 2
            })
            .await;
        }
        tokio::time::resume();
        down.choices_finished(1).await;
        memory.recovered().await;
        down.saved(1).await;
        // Longer than any acknowledgement may still take.
        tokio::time::sleep_until(made + Duration::from_secs(6)).await;
        let expected: &[u64] = if sent { &[302, 312] } else { &[] };
        assert_eq!(
            callbacks(),
            expected.iter().copied().collect(),
            "{free_at} ms"
        );
        down.acknowledged_in_time();
        bot.stop().await;
        down.close().await;
    }
}

/// The bot comes back to its own server and to another one while it skips all but
/// presses. It is out of neither until it has left again after that, and then their
/// data may go: the skipped returns hold nothing back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skipped_return_does_not_hold_a_later_purge() {
    let down = Down::alone().await;
    let mark = crate::tracing_capture::global().mark();
    let memory = Memory::cold(&down.db);
    // The last thing the bot saved of both servers is that it left them.
    for id in [HOME, OTHER] {
        sqlx::query("INSERT INTO retention_guild_purge_queue (guild_id) VALUES ($1)")
            .bind(id)
            .execute(&down.db.pool)
            .await
            .unwrap();
    }
    let queued = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT guild_id FROM retention_guild_purge_queue
             WHERE NOT starts_with(guild_id, 'returned:') ORDER BY guild_id",
        )
        .fetch_all(&down.db.pool)
        .await
        .unwrap()
    };
    let both = [HOME, OTHER].map(str::to_owned);
    let out = || memory.membership.confirmed_absent(&both);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    let fit = crate::gateway::COLD_RESUME_AHEAD;
    down.discord.change(|world| {
        world.in_other = true;
        for id in 0..fit {
            world.say(0, 1_000 + id);
        }
        world.server(0, HOME);
        world.server(0, OTHER);
        world.press(0, 301..=301);
    });
    down.acknowledged(301).await;
    assert_eq!(queued().await, both, "nothing is saved yet");
    assert!(out().is_empty(), "no READY yet");
    let watch = AtomicU64::new(0);
    let done = std::sync::atomic::AtomicBool::new(false);
    tokio::join!(
        async {
            while !done.load(Ordering::Acquire) {
                watch.fetch_max(out().len() as u64, Ordering::AcqRel);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        },
        async {
            hold.rollback().await.unwrap();
            memory.recovered().await;
            down.saved(1).await;
            done.store(true, Ordering::Release);
        }
    );
    assert_eq!(watch.into_inner(), 0, "the bot was never out of either");
    assert!(mark.text().contains("skipped=2 unread=false"));
    assert_eq!(queued().await, [""; 0], "the new session's returns count");
    assert!(out().is_empty(), "the bot is in both");

    down.discord.change(|world| {
        for id in [HOME, OTHER] {
            world.push(1, "GUILD_DELETE", json!({"id":id}));
        }
    });
    down.saved(1).await;
    assert_eq!(queued().await, both);
    assert!(out().is_empty(), "Discord has not confirmed it");
    memory.membership.ready_without_servers();
    assert_eq!(out(), both.iter().cloned().collect(), "both may go");
    bot.stop().await;
    down.close().await;
}

/// The connection has gone silent, so nothing says whether all was read. The bot
/// opens the new session all the same, and reports what it cannot know.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_connection_does_not_postpone_the_new_session() {
    let down = Down::alone().await;
    let mark = crate::tracing_capture::global().mark();
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    down.answered(BUFFERED).await;
    let silent = tokio::time::Instant::now();
    down.discord.change(|world| {
        world.in_transit = true;
        world.say(0, 616);
    });
    hold.rollback().await.unwrap();
    let saved = tokio::time::Instant::now();
    memory.recovered().await;
    assert!(saved.elapsed() < Duration::from_secs(5), "{saved:?}");
    assert_eq!(down.lost().await, [member(616)]);
    assert!(mark.text().contains("skipped=0 unread=true"));
    let opened = down.discord.see(|world| *world.opened_at.last().unwrap());
    let text = mark.text();
    let unobserved = text.lines().filter_map(|line| {
        let (_, rest) = line.split_once("unobserved_ms=")?;
        rest.split(' ').next()?.parse().ok()
    });
    let unobserved = Duration::from_millis(unobserved.max().unwrap());
    let quiet = opened.duration_since(silent);
    assert!(
        unobserved >= quiet,
        "{unobserved:?} hides part of {quiet:?}"
    );
    down.finish(bot, &memory, 0..=0, Choice::Routed, "silent connection")
        .await;
}

/// More arrives before the switch than voice may wait for. The bot records as much
/// as it may, in order, and counts the rest. No press waits, wherever it lies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_that_do_not_fit_before_the_switch_are_counted() {
    let down = Down::alone().await;
    let mark = crate::tracing_capture::global().mark();
    down.log_checkpoints().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
    let fit = crate::gateway::COLD_RESUME_AHEAD;
    down.discord.change(|world| {
        // These cost the writer nothing.
        world.idle(0, 100);
        for id in 0..2 * fit {
            world.say(0, 1_000 + id);
            if id % fit == fit - 1 {
                world.press(0, 301 + id / fit..=301 + id / fit);
            }
        }
    });
    down.acknowledged(301).await;
    down.acknowledged(302).await;
    assert_eq!(down.saved_sequence().await, 2, "nothing is saved yet");
    hold.rollback().await.unwrap();
    memory.recovered().await;
    down.saved(1).await;
    let rest: Vec<String> = (fit..2 * fit).map(|id| member(1_000 + id)).collect();
    assert_eq!(down.lost().await, rest);
    let counted = format!("skipped={fit} unread=false");
    assert!(mark.text().contains(&counted), "{counted}");
    down.finish(bot, &memory, 0..=0, Choice::Routed, "too much")
        .await;
}

/// Discord drops what it has for the old session once that is closed, so nothing
/// sent between the two sessions ever arrives. The bot says how long that was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_between_the_two_sessions_never_arrive() {
    let down = Down::new().await;
    let mark = crate::tracing_capture::global().mark();
    down.log_checkpoints().await;
    down.discord.change(|world| world.between_sessions = true);
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    memory.recovered().await;
    down.discord.see(|world| {
        let late = &world.sessions[0][world.written[0]..];
        let late: Vec<_> = late.iter().map(|packet| packet["t"].as_str()).collect();
        let kinds = ["MESSAGE_CREATE", "INTERACTION_CREATE", "GUILD_MEMBER_ADD"];
        assert_eq!(late, kinds.map(Some), "offered, and never sent to the bot");
    });
    assert_eq!(down.lost().await, [member(615), member(625)]);
    assert!(!answers(&down.rest).contains_key(&301));
    assert!(mark.text().contains("gateway_refresh_finished"));
    down.discord.change(|world| {
        world.offered_at.remove(&301);
    });
    down.finish(bot, &memory, 0..=0, Choice::Routed, "between sessions")
        .await;
}

/// The buffered presses finish one after another. Neither the server snapshot nor
/// a press on the new session waits for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_new_session_does_not_wait_for_the_buffered_presses() {
    the_new_session_does_not_wait_for(*BUFFERED.start()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_new_session_does_not_wait_for_the_replayed_presses() {
    the_new_session_does_not_wait_for(*DOWN.start()).await;
}

async fn the_new_session_does_not_wait_for(first: u64) {
    let down = Down::new().await;
    let memory = Memory::cold(&down.db);
    let hold = down.hold_rsvp(first).await;
    let bot = down.start(&memory).await;
    until("the new session", || down.discord.identifies() == 2).await;
    memory.recovered().await;
    let late = *LATE.start()..=LATE.start() + 1;
    down.discord.change(|world| {
        let session = world.sessions.len() - 1;
        for id in late.clone() {
            world.press(session, id..=id);
            world.noise(session, 2 * crate::dispatch::DISPATCH_BACKLOG);
        }
    });
    until("the late presses are acknowledged", || {
        let answers = answers(&down.rest);
        late.clone().all(|id| answers.contains_key(&id))
    })
    .await;
    assert!(
        answers(&down.rest)[&first].1.is_empty(),
        "the buffered presses are unfinished"
    );
    hold.rollback().await.unwrap();
    // What follows is about a press after recovery, not behind this traffic.
    down.saved(1).await;
    down.finish(bot, &memory, 0..=0, Choice::Routed, "unfinished presses")
        .await;
}

/// Ordinary traffic, about 85 events a second and a press every second, goes on
/// from RESUME until the bot has recovered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presses_among_ordinary_traffic_are_answered_across_the_switch() {
    let down = Down::new().await;
    let memory = Memory::cold(&down.db);
    let bot = down.start(&memory).await;
    until("RESUME", || {
        down.discord.see(|world| world.opened.len() == 2)
    })
    .await;
    let mut presses = LATE.zip(1..).peekable();
    let started = tokio::time::Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        down.discord.change(|world| {
            // Discord sends to the session that is open now.
            let session = world.sessions.len() - 1;
            world.noise(session, 1);
            if let Some((id, _)) =
                presses.next_if(|(_, second)| started.elapsed() >= Duration::from_secs(*second))
            {
                world.press(session, id..=id);
            }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    until("the new session", || down.discord.identifies() == 2).await;
    down.answered(LATE).await;
    down.finish(bot, &memory, 0..=0, Choice::Routed, "ordinary traffic")
        .await;
}

async fn connection_ends_during_the_save(end: End, choice: Choice, name: &str) {
    let down = Down::alone().await;
    let memory = Memory::cold(&down.db);
    let (bot, hold) = down.start_with_saves_held(&memory).await;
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
    down.finish(bot, &memory, 0..=0, choice, name).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Cut, Choice::Routed, "cut").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reconnect_request_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Reconnect, Choice::CutOff, "reconnect").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_session_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::TimedOut, Choice::CutOff, "timed out").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_session_during_the_save_opens_one_new_session() {
    connection_ends_during_the_save(End::Invalid, Choice::CutOff, "invalid").await;
}
