#![cfg(test)]
//! Messages that queue up while voice and leveling run: which of them share a
//! checkpoint, and what a failed checkpoint brings back.

use super::*;
use std::sync::{Condvar, Mutex};
use tokio::sync::watch;
use tokio_websockets::WebSocketStream;
use two_bot::voice_rooms::VoiceEventSink;

/// Earned XP some seconds earlier, so these messages earn nothing. The bot learns
/// that from the first.
const ALICE: &str = "501";
const BOB: &str = "502";
const CAROL: &str = "504";

/// Blocks the ordered writer on each voice update while `stalled`.
#[derive(Default)]
struct Voice {
    stalled: Mutex<bool>,
    released: Condvar,
}

impl Voice {
    fn stall(&self, stalled: bool) {
        *self.stalled.lock().unwrap() = stalled;
        self.released.notify_all();
    }
}

impl VoiceEventSink for Voice {
    fn handle(
        &self,
        event: &twilight_gateway::Event,
        _: &twilight_cache_inmemory::DefaultInMemoryCache,
    ) {
        if matches!(event, twilight_gateway::Event::VoiceStateUpdate(_)) {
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

fn message(seq: u64, author: &str) -> Value {
    json!({"op":0,"s":seq,"t":"MESSAGE_CREATE","d":{
        "guild_id":GUILD,"id":(9000 + seq).to_string(),"channel_id":"66",
        "author":{"id":author,"username":"mock-member","discriminator":"0","bot":false},
        "timestamp":format!("2026-10-01T00:00:{:02}.000+00:00", 10 + seq),"type":0,"content":"a synthetic message",
        "attachments":[],"embeds":[],"mentions":[],"mention_roles":[],
        "mention_everyone":false,"pinned":false,"tts":false
    }})
}

fn voice(seq: u64, muted: bool) -> Value {
    json!({"op":0,"s":seq,"t":"VOICE_STATE_UPDATE","d":{
        "guild_id":GUILD,"user_id":"503","channel_id":"67","session_id":"mock-voice",
        "deaf":false,"mute":false,"self_deaf":false,"self_mute":muted,
        "self_video":false,"suppress":false
    }})
}

/// The events of one session. The first stalls the writer, the rest queue.
fn session(url: &str) -> Vec<Value> {
    vec![
        ready(url, "group-session"),
        voice(2, false),
        message(3, ALICE),
        message(4, ALICE),
        message(5, BOB),
        message(6, CAROL),
        message(7, ALICE),
        message(8, ALICE),
        message(9, ALICE),
        message(10, ALICE),
        voice(11, true),
        message(12, ALICE),
        message(13, ALICE),
    ]
}

struct Discord {
    listener: TcpListener,
    url: String,
}

impl Discord {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        Self { listener, url }
    }

    /// Accept the bot and send what it has not confirmed. Returns once the bot
    /// has queued all of it: a heartbeat request is answered in order.
    async fn deliver(&self, resumed: bool) -> (Value, WebSocketStream<tokio::net::TcpStream>) {
        // Twilight gives up on connect after 10 s; under load, accept can finish
        // after that socket was closed, so hello hits BrokenPipe before the retry
        // connects. Retry only peer closes before hello is delivered.
        let hello = json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string();
        let mut retry_until = None;
        let mut ws = loop {
            let (stream, _) = match retry_until {
                Some(deadline) => tokio::time::timeout_at(deadline, self.listener.accept())
                    .await
                    .expect("the bot reconnects after closing before hello")
                    .unwrap(),
                None => self.listener.accept().await.unwrap(),
            };
            let handshake = match ServerBuilder::new().accept(stream).await {
                Ok((_, mut ws)) => ws.send(Message::text(hello.clone())).await.map(|()| ws),
                Err(error) => Err(error),
            };
            match handshake {
                Ok(ws) => break ws,
                Err(error) if closed_before_hello(&error) => {
                    let deadline = *retry_until.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_secs(20)
                    });
                    if tokio::time::Instant::now() >= deadline {
                        panic!("the bot kept closing before hello: {error}");
                    }
                }
                Err(error) => panic!("failed to accept the bot: {error}"),
            }
        };
        let opened = loop {
            let packet = read(&mut ws).await;
            if packet["op"] == 2 || packet["op"] == 6 {
                break packet;
            }
        };
        let confirmed = opened["d"]["seq"].as_u64().unwrap_or(0);
        let mut frames = session(&self.url);
        frames.retain(|frame| frame["s"].as_u64().unwrap() > confirmed);
        if resumed {
            frames.push(json!({"op":0,"s":14,"t":"RESUMED","d":{}}));
        }
        let last = frames.last().unwrap()["s"].clone();
        frames.push(json!({"op":1,"d":null}));
        for frame in frames {
            ws.send(Message::text(frame.to_string())).await.unwrap();
        }
        while read(&mut ws).await["d"] != last {}
        (opened, ws)
    }
}

fn closed_before_hello(error: &tokio_websockets::Error) -> bool {
    matches!(
        error,
        tokio_websockets::Error::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::UnexpectedEof
            )
    )
}

async fn read(ws: &mut WebSocketStream<tokio::net::TcpStream>) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(20), ws.next())
        .await
        .expect("the bot answers")
        .expect("the connection stays open")
        .unwrap();
    serde_json::from_str(message.as_text().unwrap()).unwrap()
}

struct Bot {
    runner: JoinHandle<Result<(), sqlx::Error>>,
    shutdown: watch::Sender<bool>,
}

impl Bot {
    async fn start(db: &TestDb, discord: &Discord, sink: &Arc<Voice>) -> Self {
        ensure_crypto_provider();
        let saved = load_boot_session(&db.store).await.unwrap();
        let shard = crate::gateway::build_shard(
            TOKEN.into(),
            Intents::empty(),
            saved.as_ref(),
            Some(&discord.url),
        );
        let leveling = two_bot_discord::LevelingRuntime::new(
            db.pool.clone(),
            Arc::new(
                two_bot_discord::ActionExecutor::with_proxy(
                    "mock-token".into(),
                    Some("http://127.0.0.1:1".into()),
                )
                .unwrap(),
            ),
            GUILD.parse().unwrap(),
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: true,
            },
        );
        let (shutdown, stopping) = watch::channel(false);
        let runner = tokio::spawn(run_shard(
            shard,
            Arc::new(build_pipeline(
                db.store.milestones().await.unwrap(),
                Some(leveling),
            )),
            Arc::new(RwLock::new(GatewayState::Armed)),
            db.store.clone(),
            None,
            None,
            None,
            None,
            Some(Arc::clone(sink) as Arc<dyn VoiceEventSink>),
            crate::server::shutdown_requested(stopping),
        ));
        Self { runner, shutdown }
    }

    async fn stop(self) {
        self.shutdown.send_replace(true);
        self.ended().await.expect("clean shutdown");
    }

    async fn ended(self) -> Result<(), sqlx::Error> {
        tokio::time::timeout(Duration::from_secs(20), self.runner)
            .await
            .expect("the runner ends")
            .unwrap()
    }
}

/// Log each checkpoint with the number of awards saved by then. A checkpoint at
/// `refuse` fails.
async fn prepare(db: &TestDb, refuse: i64) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at)
         VALUES ('{GUILD}', '{ALICE}', 'message', '2026-10-01T00:00:00Z');
         CREATE TABLE checkpoint_log (id bigserial, seq bigint, awards bigint);
         CREATE FUNCTION log_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             IF NEW.seq = {refuse} THEN RAISE EXCEPTION 'refused by the test'; END IF;
             INSERT INTO checkpoint_log (seq, awards)
             SELECT NEW.seq, count(*) FROM xp_awards;
             RETURN NEW;
         END $$;
         CREATE TRIGGER log_checkpoint AFTER INSERT OR UPDATE OF seq ON gateway_sessions
         FOR EACH ROW EXECUTE FUNCTION log_checkpoint();"
    )))
    .execute(&db.pool)
    .await
    .unwrap();
}

/// Every message counted once: its milestones and its XP.
async fn assert_each_message_counted_once(db: &TestDb) {
    let milestones: Vec<(String, String)> = sqlx::query_as(
        "SELECT member_id, event_type FROM events WHERE member_id IN ($1, $2, $3)
         ORDER BY member_id, id",
    )
    .bind(ALICE)
    .bind(BOB)
    .bind(CAROL)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        milestones,
        [
            (ALICE, "first_message"),
            (ALICE, "second_message"),
            (ALICE, "third_message"),
            (BOB, "first_message"),
            (CAROL, "first_message"),
        ]
        .map(|(member, kind)| (member.to_owned(), kind.to_owned()))
    );
    let awards: Vec<(String, i64)> = sqlx::query_as(
        "SELECT member_id, count(*) FROM xp_awards GROUP BY member_id ORDER BY member_id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(awards, [(BOB.to_owned(), 1), (CAROL.to_owned(), 1)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_share_checkpoints_while_voice_and_leveling_run() {
    let db = TestDb::new().await;
    prepare(&db, -1).await;
    let discord = Discord::new().await;
    let sink = Arc::new(Voice::default());
    sink.stall(true);
    let bot = Bot::start(&db, &discord, &sink).await;
    let (_, ws) = discord.deliver(false).await;
    sink.stall(false);
    wait_sequence(&db.store, 13).await;

    // The award store decides on 3, 5 and 6. Each of those ends its checkpoint, so
    // that none covers two awards. The voice updates 2 and 11 stay alone.
    let checkpoints: Vec<(i64, i64)> =
        sqlx::query_as("SELECT seq, awards FROM checkpoint_log ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        checkpoints,
        [
            (1, 0),
            (2, 0),
            (3, 0),
            (5, 1),
            (6, 2),
            (10, 2),
            (11, 2),
            (13, 2)
        ]
    );
    assert_each_message_counted_once(&db).await;
    bot.stop().await;
    drop(ws);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_shared_checkpoint_brings_its_messages_back_once() {
    let db = TestDb::new().await;
    prepare(&db, 5).await;
    let discord = Discord::new().await;
    let sink = Arc::new(Voice::default());
    sink.stall(true);
    let bot = Bot::start(&db, &discord, &sink).await;
    let (_, ws) = discord.deliver(false).await;
    sink.stall(false);
    bot.ended().await.expect_err("the checkpoint fails");
    drop(ws);
    // Bob's XP is saved, his message and Alice's second one are not.
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 3);

    sqlx::raw_sql("DROP TRIGGER log_checkpoint ON gateway_sessions")
        .execute(&db.pool)
        .await
        .unwrap();
    let bot = Bot::start(&db, &discord, &sink).await;
    let (opened, ws) = discord.deliver(true).await;
    assert_eq!((&opened["op"], &opened["d"]["seq"]), (&json!(6), &json!(3)));
    wait_sequence(&db.store, 14).await;
    assert_each_message_counted_once(&db).await;
    bot.stop().await;
    drop(ws);
    db.close().await;
}
