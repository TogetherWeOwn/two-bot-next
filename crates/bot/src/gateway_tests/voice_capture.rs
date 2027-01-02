//! Voice frames over a real socket, through the shard runner, into `events`.

use super::*;
use two_bot::voice_rooms::VoiceEventSink;
use two_bot_discord::{NoInvites, OrderedLevelingPipeline};

/// A real guild ID. A full snapshot of any other is refused.
const HOME: &str = "444444444444444444";

/// Asks for a fresh IDENTIFY after a cold RESUME, as the production voice sink does.
struct NeedsSnapshot;

impl VoiceEventSink for NeedsSnapshot {
    fn handle(
        &self,
        _: &twilight_gateway::Event,
        _: &twilight_cache_inmemory::DefaultInMemoryCache,
    ) {
    }
    fn presence(&self, _: &twilight_model::gateway::payload::incoming::PresenceUpdate) {}
    fn disconnect(&self) {}
    fn needs_bootstrap(&self, cache: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
        cache.current_user().is_none()
    }
}

pub(super) fn voice(seq: u64, member: u64, bot: bool, channel: Option<u64>, mute: bool) -> Value {
    json!({"op":0,"s":seq,"t":"VOICE_STATE_UPDATE","d":{
        "guild_id":HOME,"user_id":member.to_string(),"channel_id":channel.map(|c| c.to_string()),
        "session_id":format!("voice-{member}"),"deaf":false,"mute":false,"self_deaf":false,
        "self_mute":mute,"self_video":false,"suppress":false,
        "member":{"user":{"id":member.to_string(),"username":"fixture","discriminator":"0","bot":bot},
            "roles":[],"deaf":false,"mute":false,"joined_at":"2026-01-01T00:00:00+00:00","flags":0}}})
}

fn snapshot(seq: u64, occupied: &[(u64, u64)]) -> Value {
    let fixture = include_str!("../../tests/fixtures/voice_guild.json")
        .replace("\"100\"", &format!("\"{HOME}\""));
    let mut guild: Value = serde_json::from_str(&fixture).unwrap();
    guild["voice_states"] = occupied
        .iter()
        .map(|(member, channel)| {
            let mut state = voice(0, *member, false, Some(*channel), false)["d"].take();
            state.as_object_mut().unwrap().remove("guild_id");
            state
        })
        .collect();
    json!({"op":0,"s":seq,"t":"GUILD_CREATE","d":guild})
}

/// Each connection sends its frames once the client has authenticated.
async fn gateway(session: &'static str, connections: Vec<Vec<Value>>) -> MockGateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let resume_url = url.clone();
    let (sender, auth) = mpsc::channel(4);
    let task = tokio::spawn(async move {
        for frames in connections {
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(Message::text(
                json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string(),
            ))
            .await
            .unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let Some(text) = message.as_text() else {
                    continue;
                };
                let packet: Value = serde_json::from_str(text).unwrap();
                match packet["op"].as_u64() {
                    Some(1) => ws
                        .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                        .await
                        .unwrap(),
                    Some(op @ (2 | 6)) => {
                        sender.send(packet).await.unwrap();
                        if op == 2 {
                            let mut packet = ready(&resume_url, session);
                            packet["d"]["guilds"] = json!([{"id":HOME,"unavailable":true}]);
                            ws.send(Message::text(packet.to_string())).await.unwrap();
                        }
                        for frame in &frames {
                            ws.send(Message::text(frame.to_string())).await.unwrap();
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    MockGateway { url, auth, task }
}

/// One process lifetime: load the checkpoint and boot state, then run the shard.
async fn boot(db: &TestDb, url: &str) -> JoinHandle<Result<(), sqlx::Error>> {
    ensure_crypto_provider();
    let saved = load_boot_session(&db.store).await.unwrap();
    let shard = crate::gateway::build_shard(
        TOKEN.into(),
        two_bot_discord::gateway_intents(false),
        saved.as_ref(),
        Some(url),
    );
    let buffer = GatewayFunnelBuffer::from_milestones(db.store.milestones().await.unwrap());
    let pipeline = Arc::new(OrderedLevelingPipeline::with_shared_cache(
        buffer.clone(),
        None,
        NoInvites,
        buffer,
        crate::voice_snapshot::new_shared_cache(),
    ));
    pipeline.restore_voice_rooms(
        HOME.parse().unwrap(),
        db.store
            .open_voice_rooms(Duration::from_secs(5))
            .await
            .unwrap(),
    );
    tokio::spawn(run_shard(
        shard,
        pipeline,
        Arc::new(RwLock::new(GatewayState::Armed)),
        db.store.clone(),
        None,
        None,
        None,
        None,
        Some(Arc::new(NeedsSnapshot)),
        std::future::pending(),
    ))
}

/// Saved voice boundaries in commit order: member, kind, room, start known.
async fn boundaries(db: &TestDb) -> Vec<(String, String, String, Option<bool>)> {
    sqlx::query_as(
        "SELECT member_id, replace(event_type, 'voice_session_', ''), source,
                (metadata::jsonb->>'startKnown')::boolean
         FROM events WHERE event_type LIKE 'voice_session_%' ORDER BY id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

fn row(
    member: u64,
    kind: &str,
    room: u64,
    known: Option<bool>,
) -> (String, String, String, Option<bool>) {
    (
        member.to_string(),
        kind.into(),
        format!("channel:{room}"),
        known,
    )
}

#[tokio::test]
async fn voice_boundaries_reach_events_across_a_restart() {
    let mut db = TestDb::new().await;
    db.store = GatewaySessionStore::new(db.pool.clone(), HOME.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
    );
    let mut first = gateway(
        "before-restart",
        vec![vec![
            snapshot(2, &[(81, 500)]),
            voice(3, 77, false, Some(500), false),
            voice(4, 77, false, Some(500), true),
            voice(5, 77, false, Some(501), false),
            voice(6, 78, false, Some(501), false),
            voice(7, 79, false, Some(501), false),
            voice(8, 80, true, Some(501), false),
            voice(9, 81, false, None, false),
            voice(10, 82, false, Some(500), false),
            voice(11, 82, false, None, false),
        ]],
    )
    .await;
    let runner = boot(&db, &first.url).await;
    assert_eq!(first.authentication().await["op"], 2);
    wait_sequence(&db.store, 11).await;
    runner.abort();
    let _ = runner.await;
    first.task.abort();
    let before = vec![
        row(77, "start", 500, None),
        row(77, "end", 500, Some(true)),
        row(77, "start", 501, None),
        row(78, "start", 501, None),
        row(79, "start", 501, None),
        // In the room before the bot connected, so only the end was seen.
        row(81, "end", 500, Some(false)),
        row(82, "start", 500, None),
        row(82, "end", 500, Some(true)),
    ];
    assert_eq!(boundaries(&db).await, before);

    // The frames Discord held while the process was down, then a new session.
    let mut second = gateway(
        "after-restart",
        vec![
            vec![
                voice(12, 77, false, None, false),
                voice(13, 78, false, Some(500), false),
                voice(14, 79, false, Some(501), true),
                json!({"op":0,"s":15,"t":"RESUMED","d":{}}),
            ],
            vec![
                snapshot(2, &[(78, 500), (79, 501)]),
                voice(3, 78, false, Some(501), false),
                voice(4, 79, false, None, false),
                voice(5, 78, false, None, false),
            ],
        ],
    )
    .await;
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&second.url)
        .execute(&db.pool)
        .await
        .unwrap();
    let runner = boot(&db, &second.url).await;
    let resume = second.authentication().await;
    assert_eq!(
        (resume["op"].clone(), resume["d"]["seq"].clone()),
        (json!(6), json!(11))
    );
    assert_eq!(second.authentication().await["op"], 2);
    wait_sequence(&db.store, 5).await;
    runner.abort();
    let _ = runner.await;
    second.task.abort();
    let after = boundaries(&db).await;
    assert_eq!(
        after[before.len()..],
        [
            // The restart lost the start time, not the fact that they left.
            row(77, "end", 501, Some(false)),
            row(78, "end", 501, Some(false)),
            row(78, "start", 500, None),
            row(78, "end", 500, Some(false)),
            row(78, "start", 501, None),
            row(79, "end", 501, Some(false)),
            row(78, "end", 501, Some(true)),
        ]
    );
    db.close().await;
}
