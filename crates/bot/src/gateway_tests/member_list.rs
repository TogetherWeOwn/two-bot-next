//! The member list request against the real shard loop, with Discord's answers
//! scripted: a refusal must not stop the gateway or leave the list missing.

use super::*;
use crate::gateway::ShardState;
use tokio::time::Instant;
use twilight_model::id::{marker::GuildMarker, Id};
use two_bot::live_gateway::LiveGateway;
use two_bot_testsupport::TestDatabase;

const HOME: &str = "222222222222222222";
const OTHER: &str = "333333333333333333";
const RETRY_AFTER: f64 = 1.5;

/// One gateway connection: frames go in, the bot's member list requests come out.
struct Discord {
    url: String,
    frames: mpsc::Sender<Value>,
    requests: mpsc::Receiver<Value>,
    task: JoinHandle<()>,
}

impl Discord {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (frames, mut input) = mpsc::channel::<Value>(16);
        let (asked, requests) = mpsc::channel(16);
        let first = ready(&url, "member-list-session");
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            let hello = json!({"op":10,"d":{"heartbeat_interval":45_000}});
            ws.send(Message::text(hello.to_string())).await.unwrap();
            loop {
                let reply = tokio::select! {
                    Some(frame) = input.recv() => frame,
                    message = ws.next() => {
                        let Some(Ok(message)) = message else { break };
                        let Some(text) = message.as_text() else { break };
                        let packet: Value = serde_json::from_str(text).unwrap();
                        match packet["op"].as_u64() {
                            Some(1) => json!({"op":11,"d":null}),
                            Some(2) => first.clone(),
                            Some(8) => {
                                asked.send(packet["d"].clone()).await.unwrap();
                                continue;
                            }
                            _ => continue,
                        }
                    }
                };
                if ws.send(Message::text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        });
        Self {
            url,
            frames,
            requests,
            task,
        }
    }

    async fn send(&self, sequence: u64, kind: &str, data: Value) {
        let frame = json!({"op":0,"s":sequence,"t":kind,"d":data});
        self.frames.send(frame).await.unwrap();
    }

    async fn next_request(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(20), self.requests.recv())
            .await
            .expect("the bot asks for the member list")
            .unwrap()
    }
}

struct Bot {
    discord: Discord,
    db: TestDatabase,
    store: GatewaySessionStore,
    pipeline: Arc<crate::gateway::GatewayPipeline>,
    logs: crate::logging::Capture,
    stop: tokio::sync::oneshot::Sender<()>,
    runner: JoinHandle<Result<(), sqlx::Error>>,
}

impl Bot {
    /// The website feed is on. `None` without a test database.
    async fn start(snapshot_owner: bool) -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the test database"
            );
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
        ensure_crypto_provider();
        let discord = Discord::start().await;
        let store = GatewaySessionStore::new(db.pool().clone(), HOME.to_owned(), 0)
            .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
                Some(&discord.url),
            ));
        let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));
        let owner = snapshot_owner.then(|| {
            let (live, _) = LiveGateway::for_guild(HOME.parse().unwrap(), db.pool().clone());
            Arc::new(RwLock::new(live))
        });
        let state = ShardState {
            feeds_site: true,
            snapshot_owner: owner,
            ..Arc::new(RwLock::new(GatewayState::Armed)).into()
        };
        let logs = crate::logging::Capture::default();
        let subscriber = tracing::Dispatch::new(crate::logging::capture_subscriber(logs.clone()));
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let runner = tokio::spawn(
            run_shard(
                transport::test_shard(None, &discord.url, None).unwrap(),
                Arc::clone(&pipeline),
                state,
                store.clone(),
                None,
                None,
                None,
                None,
                None,
                async move {
                    let _ = stopping.await;
                },
            )
            .with_subscriber(subscriber),
        );
        wait_sequence(&store, 1).await;
        Some(Self {
            discord,
            db,
            store,
            pipeline,
            logs,
            stop,
            runner,
        })
    }

    /// Send a frame and wait until the saved position is past it.
    async fn takes(&mut self, sequence: u64, kind: &str, data: Value) {
        self.discord.send(sequence, kind, data).await;
        tokio::select! {
            () = wait_sequence(&self.store, sequence) => {}
            stopped = &mut self.runner => panic!("{kind} stopped the gateway: {stopped:?}"),
        }
    }

    fn listed(&self) -> usize {
        let home: Id<GuildMarker> = HOME.parse().unwrap();
        self.pipeline
            .cache()
            .guild_members(home)
            .map_or(0, |members| members.len())
    }

    async fn stop(mut self) {
        assert!(
            self.discord.requests.try_recv().is_err(),
            "one request too many"
        );
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), self.runner)
            .await
            .expect("gateway stops")
            .unwrap()
            .unwrap();
        self.discord.task.abort();
        self.db.close().await.unwrap();
    }
}

/// Two members, of whom this frame lists only the bot.
fn home() -> Value {
    let guild = include_str!("../../tests/fixtures/voice_guild.json")
        .replace("\"100\"", &format!("\"{HOME}\""));
    let mut guild: Value = serde_json::from_str(&guild).unwrap();
    guild["member_count"] = json!(2);
    guild["afk_channel_id"] = json!(null);
    guild["guild_scheduled_events"] = json!([]);
    guild
}

/// The shape Discord documents: `meta` holds the fields themselves.
fn refusal(opcode: u8, meta: Value) -> Value {
    json!({"opcode": opcode, "retry_after": RETRY_AFTER, "meta": meta})
}

#[tokio::test]
async fn a_refused_member_list_is_asked_for_again_when_discord_allows_it() {
    for snapshot_owner in [false, true] {
        let Some(mut bot) = Bot::start(snapshot_owner).await else {
            return;
        };
        bot.takes(2, "GUILD_CREATE", home()).await;
        let first = bot.discord.next_request().await;
        assert_eq!(first["guild_id"], HOME);
        assert_eq!(first["nonce"].is_string(), snapshot_owner, "{first}");
        assert_eq!(bot.listed(), 1);

        let mut meta = json!({"guild_id": HOME});
        if snapshot_owner {
            meta["nonce"] = first["nonce"].clone();
        }
        let refused = Instant::now();
        bot.takes(3, "RATE_LIMITED", refusal(8, meta)).await;
        // Neither a limit on something else nor another server's is ours to repeat.
        bot.takes(4, "RATE_LIMITED", refusal(31, json!({"guild_ids": [HOME]})))
            .await;
        bot.takes(5, "RATE_LIMITED", refusal(8, json!({"guild_id": OTHER})))
            .await;

        let again = bot.discord.next_request().await;
        assert!(refused.elapsed() >= Duration::from_secs_f64(RETRY_AFTER));
        assert_eq!(again["guild_id"], HOME);
        assert_eq!(again["query"], "");
        assert_eq!(again["nonce"], first["nonce"]);

        let member = |id: &str| {
            json!({
                "user": {"id": id, "username": "fixture", "discriminator": "0", "bot": id == "999"},
                "roles": [], "deaf": false, "mute": false, "flags": 0, "pending": false,
                "joined_at": "2026-09-30T00:00:00.000000+00:00",
            })
        };
        let mut list = json!({
            "guild_id": HOME, "chunk_index": 0, "chunk_count": 1,
            "not_found": [], "members": [member("998"), member("999")],
        });
        // Discord leaves the nonce out when the request had none.
        if snapshot_owner {
            list["nonce"] = first["nonce"].clone();
        }
        bot.takes(6, "GUILD_MEMBERS_CHUNK", list).await;
        assert_eq!(bot.listed(), 2);

        let lines = bot.logs.lines();
        let refusals: Vec<_> = lines
            .iter()
            .filter(|line| line["msg"] == "gateway_request_refused")
            .map(|line| (line["opcode"].as_u64(), line["asks_again"].as_bool()))
            .collect();
        assert_eq!(
            refusals,
            [
                (Some(8), Some(true)),
                (Some(31), Some(false)),
                (Some(8), Some(false)),
            ]
        );
        bot.stop().await;
    }
}

#[tokio::test]
async fn only_the_configured_server_is_asked_for_its_members() {
    let Some(mut bot) = Bot::start(false).await else {
        return;
    };
    let outage = |guild: &str| json!({"id": guild, "unavailable": true});
    bot.takes(2, "GUILD_CREATE", outage(OTHER)).await;
    // Nobody can be listed during an outage. The server's return asks.
    bot.takes(3, "GUILD_CREATE", outage(HOME)).await;
    bot.takes(4, "GUILD_CREATE", home()).await;
    assert_eq!(bot.discord.next_request().await["guild_id"], HOME);
    bot.takes(5, "GUILD_DELETE", outage(OTHER)).await;
    bot.stop().await;
}
