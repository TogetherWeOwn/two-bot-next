#![cfg(test)]
//! A burst larger than the dispatch queue, followed by ID from Discord to the
//! voice sink across a stalled writer, a restart and a lost connection.

use super::*;
use std::sync::{Condvar, Mutex};
use tokio::sync::watch;
use two_bot::voice_rooms::VoiceEventSink;

const BURST: u64 = 200;
const WAITS: &str = "two_bot_gateway_dispatch_waits_total ";

/// Discord's side of one session. It keeps every dispatch, so a RESUME
/// replays exactly what the bot has not confirmed.
struct FakeDiscord {
    url: String,
    log: watch::Sender<Vec<Value>>,
    cut: watch::Sender<u64>,
    /// `(opcode, resume sequence)` of every IDENTIFY and RESUME.
    opened: Arc<Mutex<Vec<(u64, u64)>>>,
    task: JoinHandle<()>,
}

impl FakeDiscord {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let log = watch::channel(vec![ready(&url, "burst-session")]).0;
        let cut = watch::channel(0).0;
        let opened = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(Self::serve(
            listener,
            log.clone(),
            cut.clone(),
            Arc::clone(&opened),
        ));
        Self {
            url,
            log,
            cut,
            opened,
            task,
        }
    }

    async fn serve(
        listener: TcpListener,
        log: watch::Sender<Vec<Value>>,
        cut: watch::Sender<u64>,
        opened: Arc<Mutex<Vec<(u64, u64)>>>,
    ) {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok((_, ws)) = ServerBuilder::new().accept(stream).await else {
                continue;
            };
            let (mut to_bot, mut from_bot) = ws.split();
            let mut cut = cut.subscribe();
            let mut news = log.subscribe();
            let hello = json!({"op":10,"d":{"heartbeat_interval":45000}});
            let _ = to_bot.send(Message::text(hello.to_string())).await;
            let mut sent = None;
            loop {
                if let Some(sent) = sent.as_mut() {
                    let pending = news.borrow_and_update()[*sent..].to_vec();
                    *sent += pending.len();
                    let mut closed = false;
                    for packet in pending {
                        closed |= to_bot
                            .send(Message::text(packet.to_string()))
                            .await
                            .is_err();
                    }
                    if closed {
                        break;
                    }
                }
                tokio::select! {
                    _ = cut.changed() => break,
                    _ = news.changed(), if sent.is_some() => {}
                    message = from_bot.next() => {
                        let Some(Ok(message)) = message else { break };
                        let Some(text) = message.as_text() else { continue };
                        let packet: Value = serde_json::from_str(text).unwrap();
                        match packet["op"].as_u64() {
                            Some(1) => {
                                let ack = Message::text("{\"op\":11,\"d\":null}".to_owned());
                                let _ = to_bot.send(ack).await;
                            }
                            Some(2) => {
                                opened.lock().unwrap().push((2, 0));
                                sent = Some(0);
                            }
                            Some(6) => {
                                let from = packet["d"]["seq"].as_u64().unwrap();
                                opened.lock().unwrap().push((6, from));
                                log.send_modify(|log| {
                                    let next = log.len() + 1;
                                    log.push(json!({"op":0,"s":next,"t":"RESUMED","d":{}}));
                                });
                                sent = Some(usize::try_from(from).unwrap());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn press(&self, ids: std::ops::RangeInclusive<u64>) {
        self.log.send_modify(|log| {
            for id in ids {
                let mut press = rsvp::interaction(log.len() as u64 + 1, "going");
                press["d"]["id"] = json!(id.to_string());
                log.push(press);
            }
        });
    }

    fn drop_connection(&self) {
        self.cut.send_modify(|cut| *cut += 1);
    }

    fn opened(&self) -> Vec<(u64, u64)> {
        self.opened.lock().unwrap().clone()
    }

    /// The press IDs at or below a saved cursor: what Discord will not resend.
    fn confirmed(&self, sequence: u64) -> Vec<u64> {
        self.log.borrow()[..usize::try_from(sequence).unwrap()]
            .iter()
            .filter(|packet| packet["t"] == "INTERACTION_CREATE")
            .map(|packet| packet["d"]["id"].as_str().unwrap().parse().unwrap())
            .collect()
    }
}

/// Stands in for the voice responder: it records each press it is given and
/// blocks the ordered writer while `stalled`.
#[derive(Default)]
struct Presses {
    ran: Mutex<Vec<u64>>,
    stalled: Mutex<bool>,
    released: Condvar,
}

impl Presses {
    fn stall(&self, stalled: bool) {
        *self.stalled.lock().unwrap() = stalled;
        self.released.notify_all();
    }

    fn ran(&self) -> Vec<u64> {
        self.ran.lock().unwrap().clone()
    }

    async fn wait_for(&self, count: u64) {
        let arrived = tokio::time::timeout(Duration::from_secs(20), async {
            while (self.ran().len() as u64) < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            arrived.is_ok(),
            "{} of {count} presses ran",
            self.ran().len()
        );
    }
}

impl VoiceEventSink for Presses {
    fn handle(
        &self,
        event: &twilight_gateway::Event,
        _: &twilight_cache_inmemory::DefaultInMemoryCache,
    ) {
        if let twilight_gateway::Event::InteractionCreate(press) = event {
            self.ran.lock().unwrap().push(press.id.get());
            let stalled = self.stalled.lock().unwrap();
            drop(self.released.wait_while(stalled, |stalled| *stalled));
        }
    }
    fn presence(&self, _: &twilight_model::gateway::payload::incoming::PresenceUpdate) {}
    fn disconnect(&self) {}
    fn needs_bootstrap(&self, _: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
        false
    }
}

struct Bot {
    runner: JoinHandle<Result<(), sqlx::Error>>,
    state: Arc<RwLock<GatewayState>>,
    shutdown: watch::Sender<bool>,
}

impl Bot {
    async fn start(db: &TestDb, discord: &FakeDiscord, presses: &Arc<Presses>) -> Self {
        ensure_crypto_provider();
        let saved = load_boot_session(&db.store).await.unwrap();
        let shard = crate::gateway::build_shard(
            TOKEN.into(),
            Intents::empty(),
            saved.as_ref(),
            Some(&discord.url),
        );
        let state = Arc::new(RwLock::new(GatewayState::Armed));
        let (shutdown, stopping) = watch::channel(false);
        let runner = tokio::spawn(run_shard(
            shard,
            Arc::new(build_pipeline(db.store.milestones().await.unwrap(), None)),
            Arc::clone(&state),
            db.store.clone(),
            None,
            None,
            None,
            None,
            Some(Arc::clone(presses) as Arc<dyn VoiceEventSink>),
            crate::server::shutdown_requested(stopping),
        ));
        Self {
            runner,
            state,
            shutdown,
        }
    }

    /// Send a burst while the writer is stuck on its first press, and return
    /// once the queue is full (or the bot gave up on it).
    async fn overfill(&self, discord: &FakeDiscord, presses: &Presses) {
        let before = rsvp::global_series(WAITS);
        presses.stall(true);
        discord.press(1..=BURST);
        presses.wait_for(1).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while rsvp::global_series(WAITS) == before
                && *self.state.read().await != GatewayState::Draining
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the burst fills the queue");
    }

    async fn stop(self) {
        self.shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(20), self.runner)
            .await
            .expect("bounded shutdown")
            .unwrap()
            .expect("clean shutdown");
    }
}

async fn finish(db: TestDb, discord: FakeDiscord, bot: Bot) {
    bot.stop().await;
    let cursor = db.store.load().await.unwrap().unwrap().sequence;
    assert_eq!(cursor, discord.log.borrow().len() as u64);
    discord.task.abort();
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_past_the_queue_runs_every_press_once_and_in_order() {
    let db = TestDb::new().await;
    let discord = FakeDiscord::new().await;
    let presses = Arc::new(Presses::default());
    let bot = Bot::start(&db, &discord, &presses).await;
    bot.overfill(&discord, &presses).await;
    presses.stall(false);
    presses.wait_for(BURST).await;
    discord.press(BURST + 1..=BURST + 1);
    presses.wait_for(BURST + 1).await;
    assert_eq!(presses.ran(), (1..=BURST + 1).collect::<Vec<_>>());
    let last = discord.log.borrow().len() as u64;
    wait_sequence(&db.store, last).await;
    wait_connected(&bot.state).await;
    assert_eq!(discord.opened(), [(2, 0)], "the connection never dropped");
    finish(db, discord, bot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_with_a_full_queue_replays_only_the_presses_that_never_ran() {
    let db = TestDb::new().await;
    let discord = FakeDiscord::new().await;
    let presses = Arc::new(Presses::default());
    let bot = Bot::start(&db, &discord, &presses).await;
    bot.overfill(&discord, &presses).await;
    bot.shutdown.send_replace(true);
    presses.stall(false);
    bot.stop().await;
    let cursor = db.store.load().await.unwrap().unwrap().sequence;
    let ran = presses.ran();
    assert!(
        ran.len() < BURST as usize,
        "the restart interrupts the burst"
    );
    assert_eq!(
        ran,
        discord.confirmed(cursor),
        "each press that ran is saved"
    );

    let bot = Bot::start(&db, &discord, &presses).await;
    presses.wait_for(BURST).await;
    discord.press(BURST + 1..=BURST + 1);
    presses.wait_for(BURST + 1).await;
    assert_eq!(presses.ran(), (1..=BURST + 1).collect::<Vec<_>>());
    assert_eq!(discord.opened(), [(2, 0), (6, cursor)]);
    finish(db, discord, bot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_lost_while_the_queue_is_full_resumes_without_repeats() {
    let db = TestDb::new().await;
    let discord = FakeDiscord::new().await;
    let presses = Arc::new(Presses::default());
    let bot = Bot::start(&db, &discord, &presses).await;
    bot.overfill(&discord, &presses).await;
    discord.drop_connection();
    discord.press(BURST + 1..=2 * BURST);
    presses.stall(false);
    presses.wait_for(2 * BURST).await;
    discord.press(2 * BURST + 1..=2 * BURST + 1);
    presses.wait_for(2 * BURST + 1).await;
    assert_eq!(presses.ran(), (1..=2 * BURST + 1).collect::<Vec<_>>());
    let opened = discord.opened();
    assert_eq!(opened.iter().map(|open| open.0).collect::<Vec<_>>(), [2, 6]);
    finish(db, discord, bot).await;
}
