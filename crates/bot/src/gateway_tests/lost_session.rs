#![cfg(test)]
//! What a full dispatch queue costs when Discord ends the session: every press
//! accounted for by ID when RESUME works, and when 4007, 4009 or an invalid
//! session (opcode 9) forces a new IDENTIFY instead.
//!
//! The fake keeps Discord's documented contract: RESUME replays one session's
//! dispatches after the given sequence, and a new session starts empty.
//!
//! Each case also states how often operators hear of possible loss.

use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::Mutex;
use tokio::net::TcpSocket;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_websockets::CloseCode;
use two_bot::voice_rooms::VoiceEventSink;

const BURST: u64 = 200;
/// Pressed while no connection is open.
const DURING_OUTAGE: u64 = BURST + 1;
/// Pressed as soon as Discord has accepted the new RESUME or IDENTIFY.
const ON_REOPEN: u64 = BURST + 2;
/// Pressed once everything recovered.
const FRESH: u64 = BURST + 3;
/// One running, 64 queued and one held.
const READ_WHEN_FULL: u64 = 66;
/// Bytes added to each press, so the burst does not fit in the socket buffers
/// and a paused reader leaves presses at Discord, not in the kernel.
const PADDING: usize = 16 * 1024;
const ANSWER_WINDOW: Duration = Duration::from_secs(3);
const HANDLER: Duration = Duration::from_millis(30);
const FIRST_HANDLER: Duration = Duration::from_millis(1500);
/// Past the 20 s handler limit.
const STUCK_HANDLER: Duration = Duration::from_secs(22);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    InvalidSession,
    Close(u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// The TCP connection goes away without a close frame.
    Cut,
    Close(u16),
    /// Opcode 9 that still allows RESUME.
    Resumable,
}

#[derive(Default)]
struct Session {
    log: Vec<Value>,
    /// Dispatches handed to the socket.
    offered: usize,
}

struct Press {
    at: Instant,
    /// Session and sequence, or none when no session could receive it.
    delivery: Option<(usize, u64)>,
    answered: Option<Duration>,
}

#[derive(Default)]
struct World {
    sessions: Vec<Session>,
    live: Option<usize>,
    refusal: Option<Refusal>,
    /// IDENTIFYs still to answer with opcode 9.
    refuse_identifies: usize,
    /// `(opcode, session, sequence)` of every IDENTIFY and RESUME.
    opened: Vec<(u64, usize, u64)>,
    presses: BTreeMap<u64, Press>,
}

#[derive(Clone)]
struct Discord {
    url: String,
    world: Arc<Mutex<World>>,
    news: watch::Sender<()>,
    end: watch::Sender<Option<End>>,
}

impl Discord {
    async fn new() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let discord = Self {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            world: Arc::default(),
            news: watch::channel(()).0,
            end: watch::channel(None).0,
        };
        tokio::spawn(discord.clone().serve(listener));
        discord
    }

    async fn serve(self, listener: TcpListener) {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok((_, ws)) = ServerBuilder::new().accept(stream).await {
                self.connection(ws).await;
            }
        }
    }

    async fn connection(&self, ws: tokio_websockets::WebSocketStream<tokio::net::TcpStream>) {
        let (mut to_bot, mut from_bot) = ws.split();
        let mut news = self.news.subscribe();
        let mut end = self.end.subscribe();
        let hello = json!({"op":10,"d":{"heartbeat_interval":41250}});
        let _ = to_bot.send(Message::text(hello.to_string())).await;
        let mut stream: Option<(usize, usize)> = None;
        let mut flushing = false;
        let closing = loop {
            news.borrow_and_update();
            if let (Some((session, next)), false) = (stream, flushing) {
                if let Some(packet) = self.offer(session, next) {
                    if to_bot.feed(Message::text(packet)).await.is_err() {
                        return;
                    }
                    stream = Some((session, next + 1));
                    flushing = true;
                }
            }
            tokio::select! {
                biased;
                _ = end.changed() => {
                    let how = end.borrow_and_update().unwrap();
                    match how {
                        End::Cut => return,
                        End::Close(code) => {
                            self.world.lock().unwrap().live = None;
                            break Refusal::Close(code);
                        }
                        End::Resumable => {
                            let invalid = Message::text("{\"op\":9,\"d\":true}".to_owned());
                            let _ = to_bot.send(invalid).await;
                            while let Some(Ok(_)) = from_bot.next().await {}
                            return;
                        }
                    }
                }
                flushed = to_bot.flush(), if flushing => {
                    if flushed.is_err() {
                        return;
                    }
                    flushing = false;
                }
                _ = news.changed(), if !flushing => {}
                message = from_bot.next() => {
                    let Some(Ok(message)) = message else { return };
                    let Some(text) = message.as_text() else { continue };
                    let packet: Value = serde_json::from_str(text).unwrap();
                    match self.receive(&packet) {
                        Reply::None => {}
                        Reply::Ack => {
                            let ack = Message::text("{\"op\":11,\"d\":null}".to_owned());
                            let _ = to_bot.feed(ack).await;
                            flushing = true;
                        }
                        Reply::Stream(session, next) => stream = Some((session, next)),
                        Reply::Refuse(refusal) => break refusal,
                    }
                }
            }
        };
        let farewell = match closing {
            Refusal::InvalidSession => Message::text("{\"op\":9,\"d\":false}".to_owned()),
            Refusal::Close(code) => Message::close(Some(CloseCode::try_from(code).unwrap()), ""),
        };
        let _ = to_bot.send(farewell).await;
        while let Some(Ok(_)) = from_bot.next().await {}
    }

    fn offer(&self, session: usize, next: usize) -> Option<String> {
        let mut world = self.world.lock().unwrap();
        let session = &mut world.sessions[session];
        let packet = session.log.get(next)?.to_string();
        session.offered = session.offered.max(next + 1);
        Some(packet)
    }

    fn receive(&self, packet: &Value) -> Reply {
        let mut world = self.world.lock().unwrap();
        match packet["op"].as_u64() {
            Some(1) => Reply::Ack,
            Some(2) => {
                if !world.sessions.is_empty() && world.refuse_identifies > 0 {
                    world.refuse_identifies -= 1;
                    let refused = world.sessions.len();
                    world.opened.push((2, refused, 0));
                    return Reply::Refuse(Refusal::InvalidSession);
                }
                let session = world.sessions.len();
                world.sessions.push(Session {
                    log: vec![ready(&self.url, &format!("session-{session}"))],
                    ..Session::default()
                });
                world.live = Some(session);
                world.opened.push((2, session, 0));
                Reply::Stream(session, 0)
            }
            Some(6) => {
                let sequence = packet["d"]["seq"].as_u64().unwrap();
                let session = packet["d"]["session_id"].as_str().unwrap();
                let session: usize = session["session-".len()..].parse().unwrap();
                world.opened.push((6, session, sequence));
                if let Some(refusal) = world.refusal {
                    world.live = None;
                    return Reply::Refuse(refusal);
                }
                if world.live != Some(session) {
                    return Reply::Refuse(Refusal::InvalidSession);
                }
                let session_log = &mut world.sessions[session];
                let next = session_log.log.len() + 1;
                session_log
                    .log
                    .push(json!({"op":0,"s":next,"t":"RESUMED","d":{}}));
                Reply::Stream(session, usize::try_from(sequence).unwrap())
            }
            _ => Reply::None,
        }
    }

    fn press(&self, ids: RangeInclusive<u64>) {
        let mut world = self.world.lock().unwrap();
        for id in ids {
            let delivery = world.live.map(|live| {
                let log = &mut world.sessions[live].log;
                let sequence = log.len() as u64 + 1;
                let mut press = rsvp::interaction(sequence, "going");
                press["d"]["id"] = json!(id.to_string());
                press["d"]["padding"] = json!("x".repeat(PADDING));
                log.push(press);
                (live, sequence)
            });
            world.presses.insert(
                id,
                Press {
                    at: Instant::now(),
                    delivery,
                    answered: None,
                },
            );
        }
        drop(world);
        self.news.send_replace(());
    }

    fn end(&self, end: End) {
        self.end.send_replace(Some(end));
    }

    fn answer(&self, id: u64) {
        let mut world = self.world.lock().unwrap();
        let press = world.presses.get_mut(&id).unwrap();
        let after = press.at.elapsed();
        if after < ANSWER_WINDOW {
            press.answered.get_or_insert(after);
        }
    }

    fn see<T>(&self, look: impl FnOnce(&World) -> T) -> T {
        look(&self.world.lock().unwrap())
    }

    /// Wait for the `count`th RESUME or IDENTIFY that Discord accepted.
    async fn accepted(&self, count: usize) {
        until("the session reopens", || {
            self.see(|world| {
                world
                    .live
                    .is_some_and(|live| world.sessions[live].offered > 0)
                    && world.opened.len() >= count
            })
        })
        .await;
    }

    /// Presses the first session gave the bot no later than `sequence`.
    fn up_to(&self, sequence: u64) -> BTreeSet<u64> {
        self.see(|world| {
            let ids = world.presses.iter();
            ids.filter(|(_, press)| press.delivery.is_some_and(|(s, n)| s == 0 && n <= sequence))
                .map(|(id, _)| *id)
                .collect()
        })
    }
}

enum Reply {
    None,
    Ack,
    Stream(usize, usize),
    Refuse(Refusal),
}

static PROCESS_LOG: std::sync::OnceLock<crate::tracing_capture::Mark<'static>> =
    std::sync::OnceLock::new();

/// Counters and captured logs belong to the process, so each case runs again
/// alone in its own. Returns true in the process that only waited for it.
fn ran_alone() -> bool {
    let waited = crate::tuning_test_support::isolated_log_test();
    if !waited {
        let _ = PROCESS_LOG.get_or_init(|| crate::tracing_capture::global().mark());
    }
    waited
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(45), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// The slow bounded handler. It answers a press and leaves its effect in `ran`,
/// then keeps the writer busy. The press is saved only after that.
struct Handler {
    discord: Discord,
    first: Duration,
    /// As the real voice runtime does after a restart: a cold cache needs a
    /// snapshot that only IDENTIFY brings.
    wants_snapshot: bool,
    ran: Mutex<Vec<u64>>,
}

impl Handler {
    fn new(discord: &Discord, first: Duration, wants_snapshot: bool) -> Arc<Self> {
        Arc::new(Self {
            discord: discord.clone(),
            first,
            wants_snapshot,
            ran: Mutex::default(),
        })
    }

    fn ran(&self) -> Vec<u64> {
        self.ran.lock().unwrap().clone()
    }

    async fn wait_for(&self, id: u64) {
        until(&format!("press {id} runs"), || self.ran().contains(&id)).await;
    }
}

impl VoiceEventSink for Handler {
    fn handle(
        &self,
        event: &twilight_gateway::Event,
        _: &twilight_cache_inmemory::DefaultInMemoryCache,
    ) {
        if let twilight_gateway::Event::InteractionCreate(press) = event {
            let id = press.id.get();
            self.discord.answer(id);
            self.ran.lock().unwrap().push(id);
            std::thread::sleep(if id == 1 { self.first } else { HANDLER });
        }
    }
    fn presence(&self, _: &twilight_model::gateway::payload::incoming::PresenceUpdate) {}
    fn disconnect(&self) {}
    fn needs_bootstrap(&self, cache: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
        self.wants_snapshot && cache.current_user().is_none()
    }
}

/// The gateway under the real supervisor.
struct Bot {
    service: JoinHandle<std::io::Result<()>>,
    stop: watch::Sender<bool>,
    state: Arc<RwLock<GatewayState>>,
}

impl Bot {
    async fn start(store: &GatewaySessionStore, handler: &Arc<Handler>) -> Self {
        ensure_crypto_provider();
        let saved = load_boot_session(store).await.unwrap();
        let url = Some(handler.discord.url.as_str());
        let shard =
            crate::gateway::build_shard(TOKEN.into(), Intents::empty(), saved.as_ref(), url);
        let state = Arc::new(RwLock::new(GatewayState::Armed));
        let (stop, stopping) = watch::channel(false);
        let runner = tokio::spawn(run_shard(
            shard,
            Arc::new(build_pipeline(store.milestones().await.unwrap(), None)),
            Arc::clone(&state),
            store.clone(),
            None,
            None,
            None,
            None,
            Some(Arc::clone(handler) as Arc<dyn VoiceEventSink>),
            crate::server::shutdown_requested(stopping.clone()),
        ));
        let http = async move {
            crate::server::shutdown_requested(stopping).await;
            Ok(())
        };
        let service = tokio::spawn(crate::supervise_gateway_bounded(
            runner,
            http,
            Arc::clone(&state),
            stop.clone(),
            crate::shutdown::default_deadline(),
        ));
        Self {
            service,
            stop,
            state,
        }
    }

    async fn connected(&self) {
        tokio::time::timeout(Duration::from_secs(45), async {
            while *self.state.read().await != GatewayState::Connected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the bot reports ready");
    }

    async fn stopped(self) -> Result<(), String> {
        self.service
            .await
            .unwrap()
            .map_err(|error| error.to_string())
    }

    async fn stop(self) -> Result<(), String> {
        self.stop.send_replace(true);
        self.stopped().await
    }
}

fn received_presses() -> u64 {
    rsvp::global_series("two_bot_gateway_events_total{event=\"INTERACTION_CREATE\"}")
}

fn missed_metric() -> u64 {
    rsvp::global_series("two_bot_gateway_missed_events_total ")
}

/// What operators see: the counter, and the close code of each warning. Both
/// cover the whole process, its ordinary first start included.
fn refused_sessions() -> (u64, Vec<Option<u16>>) {
    let logs = PROCESS_LOG
        .get_or_init(|| crate::tracing_capture::global().mark())
        .text();
    let codes = logs
        .lines()
        .filter(|line| line.contains("gateway_session_refused"))
        .map(|line| {
            assert!(line.contains("WARN") && line.contains("events may be lost"));
            let (_, code) = line.split_once("code=")?;
            Some(code.chars().take(4).collect::<String>().parse().unwrap())
        })
        .collect();
    let counted = rsvp::global_series("two_bot_gateway_sessions_refused_total ");
    eprintln!("SIGNAL counted={counted} warned={codes:?}");
    (counted, codes)
}

/// One report for a refused session, none for one that Discord continued.
fn assert_reported(refusal: Option<Refusal>) {
    let codes: Vec<Option<u16>> = refusal
        .map(|refusal| match refusal {
            Refusal::InvalidSession => None,
            Refusal::Close(code) => Some(code),
        })
        .into_iter()
        .collect();
    assert_eq!(refused_sessions(), (codes.len() as u64, codes));
}

struct PressTally {
    lost: BTreeSet<u64>,
    repeated: Vec<u64>,
    in_order: bool,
}

/// Where every press ended up.
fn tally_presses(discord: &Discord, ran: &[u64]) -> PressTally {
    let mut done = BTreeSet::new();
    let repeated = ran.iter().copied().filter(|id| !done.insert(*id)).collect();
    let issued: BTreeSet<u64> = discord.see(|world| world.presses.keys().copied().collect());
    let tally = PressTally {
        lost: issued.difference(&done).copied().collect(),
        repeated,
        in_order: ran.is_sorted_by(|a, b| a < b),
    };
    eprintln!(
        "TALLY ran={} lost={} repeated={:?}",
        ran.len(),
        tally.lost.len(),
        tally.repeated
    );
    tally
}

/// The burst has filled the queue and the reader is paused.
async fn fill(discord: &Discord, handler: &Handler) {
    let before = received_presses();
    until("the first session is live", || {
        discord.see(|world| world.live.is_some())
    })
    .await;
    discord.press(1..=BURST);
    until("the queue fills", || {
        received_presses() - before == READ_WHEN_FULL
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        received_presses() - before,
        READ_WHEN_FULL,
        "reading is paused"
    );
    assert_eq!(handler.ran(), [1], "the first press still runs");
    discord.see(|world| {
        let offered = world.sessions[0].offered as u64 - 1;
        assert!(offered < BURST, "the rest waits at Discord");
    });
}

/// The process stays up. Its connection ends with a full queue, and Discord
/// then accepts or refuses the RESUME.
async fn outage(end: End, refusal: Option<Refusal>) {
    if ran_alone() {
        return;
    }
    let (db, discord) = (TestDb::new().await, Discord::new().await);
    let handler = Handler::new(&discord, FIRST_HANDLER, false);
    let bot = Bot::start(&db.store, &handler).await;
    let (received, missed) = (received_presses(), missed_metric());
    bot.connected().await;
    fill(&discord, &handler).await;
    discord.world.lock().unwrap().refusal = refusal;
    discord.end(end);
    until("the connection ends", || {
        !matches!(end, End::Close(_)) || discord.see(|world| world.live.is_none())
    })
    .await;
    discord.press(DURING_OUTAGE..=DURING_OUTAGE);
    let closed = matches!(end, End::Close(_));
    let keeps_session = !closed && refusal.is_none();
    let attempts = if !closed && refusal.is_some() { 3 } else { 2 };
    discord.accepted(attempts).await;
    let read_before = if closed {
        discord.see(|world| world.sessions[0].offered as u64)
    } else {
        discord.see(|world| world.opened[1].2)
    };
    discord.press(ON_REOPEN..=ON_REOPEN);
    handler.wait_for(ON_REOPEN).await;
    bot.connected().await;
    discord.press(FRESH..=FRESH);
    handler.wait_for(FRESH).await;
    let exit = bot.stop().await;
    let read = discord.up_to(read_before);
    let total = tally_presses(&discord, &handler.ran());
    let saved = db.store.load().await.unwrap().unwrap();
    discord.see(|world| {
        let live = world.live.unwrap();
        assert_eq!(saved.session_id, format!("session-{live}"));
        assert_eq!(saved.sequence, world.sessions[live].log.len() as u64);
        assert!(world.presses[&FRESH].answered.is_some());
        assert_eq!(live, usize::from(!keeps_session));
    });
    assert_eq!(exit, Ok(()));
    assert!(total.in_order && total.repeated.is_empty());
    let mut unread: BTreeSet<u64> = (1..=DURING_OUTAGE).collect();
    unread.retain(|id| !read.contains(id));
    assert!(
        !unread.is_empty(),
        "a press during the outage is never read"
    );
    if keeps_session {
        assert_eq!(total.lost, BTreeSet::new());
        assert_eq!(received_presses() - received, FRESH, "none sent twice");
    } else {
        assert_eq!(received_presses() - received, read.len() as u64 + 2);
        assert_eq!(total.lost, unread, "read presses run, unread ones are gone");
        assert_eq!(missed_metric(), missed, "the gap counter cannot see it");
    }
    assert_reported(match end {
        End::Close(code) => Some(Refusal::Close(code)),
        _ => refusal,
    });
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_then_resume() {
    outage(End::Cut, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_then_invalid_session() {
    let refusal = Some(Refusal::InvalidSession);
    outage(End::Cut, refusal).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_then_4007() {
    outage(End::Cut, Some(Refusal::Close(4007))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_then_4009() {
    outage(End::Cut, Some(Refusal::Close(4009))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_with_4009() {
    outage(End::Close(4009), None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumable_invalid_session_then_resume() {
    outage(End::Resumable, None).await;
}

/// The first start has no session to lose, and one lost session is reported
/// once even when Discord also refuses the next IDENTIFY.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_start_is_silent_and_one_loss_is_reported_once() {
    if ran_alone() {
        return;
    }
    let (db, discord) = (TestDb::new().await, Discord::new().await);
    let handler = Handler::new(&discord, HANDLER, false);
    let bot = Bot::start(&db.store, &handler).await;
    bot.connected().await;
    discord.press(1..=3);
    handler.wait_for(3).await;
    assert_reported(None);

    {
        let mut world = discord.world.lock().unwrap();
        world.refusal = Some(Refusal::InvalidSession);
        world.refuse_identifies = 1;
    }
    discord.end(End::Cut);
    discord.accepted(4).await;
    discord.press(FRESH..=FRESH);
    handler.wait_for(FRESH).await;
    bot.connected().await;
    let exit = bot.stop().await;
    assert_eq!(exit, Ok(()));
    let opened = discord.see(|world| world.opened.iter().map(|open| open.0).collect::<Vec<_>>());
    assert_eq!(opened, [2, 6, 2, 2]);
    assert_reported(Some(Refusal::InvalidSession));
    db.close().await;
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    /// A deploy: the queue drains.
    Clean,
    /// The first handler outlives its limit. The process then stops by itself
    /// but stays up long enough for that handler to finish, as in production.
    Stuck,
    /// The process dies after the first press took effect and before the save.
    Crash,
}

/// The process ends with a full queue and a new one takes over.
async fn restart(how: Stop, refusal: Option<Refusal>, wants_snapshot: bool) {
    if ran_alone() {
        return;
    }
    let first = if how == Stop::Stuck {
        STUCK_HANDLER
    } else {
        FIRST_HANDLER
    };
    let (db, discord) = (TestDb::new().await, Discord::new().await);
    let handler = Handler::new(&discord, first, false);
    let old_pool = db.independent_pool(3).await;
    let old_store = GatewaySessionStore::new(old_pool.clone(), GUILD.to_owned(), 0)
        .with_resume_policy(db.store.resume_policy());
    let bot = Bot::start(&old_store, &handler).await;
    let missed = missed_metric();
    bot.connected().await;
    fill(&discord, &handler).await;
    let exit = match how {
        Stop::Clean => bot.stop().await,
        Stop::Stuck => bot.stopped().await,
        Stop::Crash => {
            old_pool.close().await;
            bot.service.abort();
            Err("killed".to_owned())
        }
    };
    let at_exit = db.store.load().await.unwrap().unwrap().sequence;
    if how != Stop::Clean {
        tokio::time::sleep(FIRST_HANDLER + STUCK_HANDLER - Duration::from_secs(20)).await;
    }
    let cursor = db.store.load().await.unwrap().unwrap().sequence;
    let mut ran = handler.ran();
    assert_eq!(exit.is_err(), how != Stop::Clean);
    let expected = match how {
        Stop::Clean => (READ_WHEN_FULL + 1, READ_WHEN_FULL + 1),
        Stop::Stuck => (1, 2),
        Stop::Crash => (1, 1),
    };
    assert_eq!((at_exit, cursor), expected);
    let first_run = ran.clone();

    discord.world.lock().unwrap().refusal = refusal;
    discord.press(DURING_OUTAGE..=DURING_OUTAGE);
    let handler = Handler::new(&discord, HANDLER, wants_snapshot);
    let bot = Bot::start(&db.store, &handler).await;
    discord
        .accepted(if refusal.is_some() { 3 } else { 2 })
        .await;
    if refusal.is_none() {
        until("Discord finishes the replay", || {
            discord.see(|world| {
                let session = &world.sessions[0];
                session.offered == session.log.len()
            })
        })
        .await;
    }
    discord.press(ON_REOPEN..=ON_REOPEN);
    if wants_snapshot {
        discord.accepted(3).await;
    } else {
        handler.wait_for(ON_REOPEN).await;
    }
    bot.connected().await;
    discord.press(FRESH..=FRESH);
    handler.wait_for(FRESH).await;
    let exit = bot.stop().await;
    let second_run = handler.ran();
    ran.extend(&second_run);
    let total = tally_presses(&discord, &ran);
    assert_eq!(exit, Ok(()));
    assert!(second_run.is_sorted_by(|a, b| a < b));
    let mut expected: BTreeSet<u64> = BTreeSet::new();
    if refusal.is_some() {
        expected.extend((1..=DURING_OUTAGE).filter(|id| !first_run.contains(id)));
    }
    assert_eq!(total.lost, expected);
    let repeats: &[u64] = if how == Stop::Crash && refusal.is_none() {
        &[1]
    } else {
        &[]
    };
    assert_eq!(total.repeated, repeats);
    if refusal.is_some() || wants_snapshot {
        assert_eq!(missed_metric(), missed, "the gap counter cannot see it");
    }
    // The bot opens a new session itself for the voice snapshot. That is no refusal.
    assert_reported(refusal);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_restart_then_resume() {
    restart(Stop::Clean, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_restart_then_4009() {
    restart(Stop::Clean, Some(Refusal::Close(4009)), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_restart_resumes_then_asks_for_a_snapshot() {
    restart(Stop::Clean, None, true).await;
}

/// If Discord refuses the planned IDENTIFY after an accepted cold RESUME, the
/// voluntarily abandoned session must not be reported as refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_resume_snapshot_identify_refusal_is_not_reported_as_lost() {
    if ran_alone() {
        return;
    }
    let (db, discord) = (TestDb::new().await, Discord::new().await);
    let handler = Handler::new(&discord, HANDLER, false);
    let bot = Bot::start(&db.store, &handler).await;
    bot.connected().await;
    discord.press(1..=1);
    handler.wait_for(1).await;
    assert_eq!(bot.stop().await, Ok(()));
    assert_reported(None);

    discord.world.lock().unwrap().refuse_identifies = 1;
    let handler = Handler::new(&discord, HANDLER, true);
    let bot = Bot::start(&db.store, &handler).await;
    discord.accepted(4).await;
    bot.connected().await;
    discord.press(FRESH..=FRESH);
    handler.wait_for(FRESH).await;
    assert_eq!(bot.stop().await, Ok(()));
    let opened = discord.see(|world| world.opened.iter().map(|open| open.0).collect::<Vec<_>>());
    assert_eq!(opened, [2, 6, 2, 2]);
    assert_reported(None);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stuck_handler_then_resume() {
    restart(Stop::Stuck, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stuck_handler_then_invalid_session() {
    restart(Stop::Stuck, Some(Refusal::InvalidSession), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_then_resume() {
    restart(Stop::Crash, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_then_4007() {
    restart(Stop::Crash, Some(Refusal::Close(4007)), false).await;
}
