//! A member who used `/quiet` is not advertised, on a card of their own or a friend's.

use super::super::tests::sink::{guild_event, ready_event, voice_event};
use super::*;
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::IntoResponse,
    Json, Router,
};
use serde_json::{json, Value};
use twilight_model::gateway::payload::incoming::GuildCreate;

const LOBBY: u64 = 2;
const ROLE: u64 = 3;
const DWELL: u64 = 75;
const EDIT: u64 = 10;

struct Lobby {
    db: two_bot_testsupport::TestDatabase,
    service: Arc<LobbyBeacons>,
    cache: DefaultInMemoryCache,
    live: LiveGuild,
    http: RoomHttp,
    requests: tokio::sync::mpsc::UnboundedReceiver<(Method, String, Value)>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Lobby {
    /// A guild with voice rooms 200, 201 and 202, and a loopback Discord.
    async fn open() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .expect("database");
        sqlx::raw_sql(include_str!(
            "../../../../core/tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(db.pool())
        .await
        .expect("schema");
        sqlx::query("UPDATE lobby_beacon_settings SET guild_id='100' WHERE guild_id='1'")
            .execute(db.pool())
            .await
            .expect("test guild");
        let settings = BeaconSettings::load(db.pool(), 100)
            .await
            .expect("settings")
            .expect("enabled");

        let (sent, requests) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request| {
            let sent = sent.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 65_536).await.expect("body");
                let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let path = parts.uri.path().to_owned();
                let callback = path.ends_with("/callback");
                sent.send((parts.method, path, body)).expect("record");
                if callback {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    Json(json!({"id": "70"})).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let port = listener.local_addr().expect("address").port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let executor = two_bot_discord::ActionExecutor::with_proxy(
            "fixture".into(),
            Some(format!("http://127.0.0.1:{port}")),
        )
        .expect("loopback executor");

        let service = LobbyBeacons::new(
            100,
            settings,
            db.pool().clone(),
            executor,
            AliasTable::default(),
        );
        let lobby = Self {
            db,
            service: Arc::new(service),
            cache: DefaultInMemoryCache::new(),
            live: LiveGuild::new(100),
            http: RoomHttp::for_loopback_test(port).expect("loopback writer"),
            requests,
            server,
        };
        lobby.cache.update(&ready_event());
        let Event::GuildCreate(mut event) = guild_event(&[201, 202], Permissions::all()) else {
            unreachable!("guild fixture");
        };
        let GuildCreate::Available(guild) = event.as_mut() else {
            unreachable!("available guild");
        };
        let mut role = guild.roles[0].clone();
        role.id = Id::new(ROLE);
        role.permissions = Permissions::empty();
        guild.roles.push(role);
        let mut text = guild.channels[0].clone();
        text.id = Id::new(LOBBY);
        text.kind = ChannelType::GuildText;
        guild.channels.push(text);
        lobby.observe(&Event::GuildCreate(event));
        let snapshot = snapshot_from_cache(&lobby.cache, 100).expect("snapshot");
        assert!(lobby.live.publish(snapshot));
        // The service reads the live guild only on an event, so give it one now.
        lobby.observe(&Event::Resumed);
        lobby
    }

    fn observe(&self, event: &Event) {
        self.cache.update(event);
        self.service
            .observe(event, &self.cache, || Some(self.live.clone()));
    }

    fn moves(&self, member: u64, room: Option<u64>) {
        self.observe(&voice_event(member, room));
    }

    /// Let `seconds` pass, then give every due room its turn: a tick opens one card.
    async fn passes(&mut self, seconds: u64) {
        while Arc::strong_count(&self.service) > 1 {
            tokio::task::yield_now().await;
        }
        let service = Arc::get_mut(&mut self.service).expect("no control still running");
        service.clock -= Duration::from_secs(seconds);
        for _ in 0..3 {
            self.service.tick(&self.http).await;
        }
    }

    /// The text of every card posted (`POST`) or edited (`PATCH`) since the last call.
    fn cards(&mut self, method: &Method) -> Vec<String> {
        let lobby = format!("/api/v10/channels/{LOBBY}/messages");
        std::iter::from_fn(|| self.requests.try_recv().ok())
            .filter(|(sent, path, _)| sent == method && path.starts_with(&lobby))
            .map(|(_, _, body)| body["content"].as_str().expect("card text").to_owned())
            .collect()
    }

    /// `/quiet mode`, as Discord sends it. Returns the private reply.
    async fn quiet(&mut self, member: u64, mode: &str) -> String {
        let interaction = serde_json::from_value(json!({
            "id": "10", "application_id": "999", "guild_id": "100", "type": 2, "token": "fixture",
            "attachment_size_limit": 10485760, "entitlements": [], "authorizing_integration_owners": {},
            "data": {"id": "12", "type": 1, "name": "quiet",
                     "options": [{"name": "mode", "type": 3, "value": mode}]},
            "member": {"user": {"id": member.to_string(), "username": "human", "discriminator": "0"},
                       "roles": [], "deaf": false, "mute": false, "flags": 0,
                       "joined_at": "2026-11-29T00:00:00.000000+00:00"},
        }))
        .expect("wire command");
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        let received = tokio::time::Instant::now();
        assert!(self.service.dispatch(
            &interaction,
            &identities,
            &Arc::new(ResponderAdmission::new()),
            &Arc::new(RoomHttp::for_loopback_test(1).expect("loopback transport")),
            received
        ));
        let reply = async {
            loop {
                let (_, path, body) = self.requests.recv().await.expect("a reply");
                if path.starts_with("/api/v10/webhooks/") {
                    return body["content"].as_str().expect("reply text").to_owned();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .expect("reply deadline")
    }

    async fn close(self) {
        self.server.abort();
        drop(self.service);
        self.db.close().await.expect("clean up fixture");
    }
}

fn rooms(cards: &[String]) -> Vec<&str> {
    let room = |card: &String| {
        ["<#200>", "<#201>", "<#202>"]
            .into_iter()
            .find(|room| card.contains(room))
            .expect("a voice room")
    };
    cards.iter().map(room).collect()
}

#[tokio::test]
async fn quiet_silences_the_member_who_asked_and_nobody_else() {
    let mut lobby = Lobby::open().await;
    for (member, room) in [(20, 200), (21, 201), (22, 202)] {
        lobby.moves(member, Some(room));
    }
    assert_eq!(
        lobby.quiet(20, "session").await,
        "Quiet for this voice stay."
    );
    assert_eq!(
        lobby.quiet(21, "always").await,
        "Automatic lobby cards are off for you."
    );
    lobby.passes(DWELL).await;
    assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#202>"]);

    // A new stay ends `session`. It does not end `always`.
    for (member, room) in [(20, 200), (21, 201)] {
        lobby.moves(member, None);
        lobby.moves(member, Some(room));
    }
    lobby.passes(DWELL).await;
    assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#200>"]);

    assert_eq!(
        lobby.quiet(21, "off").await,
        "Automatic lobby cards are allowed again."
    );
    lobby.moves(21, None);
    lobby.moves(21, Some(201));
    lobby.passes(DWELL).await;
    assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#201>"]);
    lobby.close().await;
}

#[tokio::test]
async fn a_friends_card_stops_inviting_once_only_a_quiet_member_is_left() {
    for (choice, closes) in [
        (None, false),
        (Some("session"), true),
        (Some("always"), true),
    ] {
        let mut lobby = Lobby::open().await;
        if choice == Some("always") {
            // Saved before this stay, so only the database knows it.
            lobby.quiet(21, "always").await;
        }
        lobby.moves(20, Some(200));
        lobby.passes(DWELL).await;
        assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#200>"]);
        lobby.moves(21, Some(200));
        if choice == Some("session") {
            lobby.quiet(21, "session").await;
        }
        lobby.passes(EDIT).await;
        let together = lobby.cards(&Method::PATCH).pop().expect("two in voice");
        assert!(
            together.starts_with("**Open Lobby · 2 in voice**"),
            "{choice:?}"
        );

        lobby.moves(20, None);
        lobby.passes(EDIT).await;
        lobby.passes(EDIT).await;
        let alone = lobby.cards(&Method::PATCH).pop().expect("one in voice");
        assert_eq!(
            alone.contains("Waiting for +1"),
            !closes,
            "{choice:?}: {alone}"
        );
        assert_eq!(alone.starts_with("**Closed"), closes, "{choice:?}: {alone}");
        lobby.passes(DWELL).await;
        assert!(lobby.cards(&Method::POST).is_empty(), "{choice:?}");
        lobby.close().await;
    }
}

fn unknown_voice_event(member: u64, channel: Option<u64>) -> Event {
    Event::VoiceStateUpdate(Box::new(
        serde_json::from_value(json!({
            "guild_id": "100",
            "user_id": member.to_string(),
            "channel_id": channel.map(|id| id.to_string()),
            "session_id": "voice",
            "deaf": false,
            "mute": false,
            "self_deaf": false,
            "self_mute": false,
            "self_video": false,
            "suppress": false,
        }))
        .expect("voice state without member"),
    ))
}

#[tokio::test]
async fn a_friends_card_closes_when_multiple_remaining_guests_are_all_quiet() {
    for (first, second, closes) in [
        (None, None, false),
        (Some("session"), None, false),
        (Some("always"), None, false),
        (Some("session"), Some("session"), true),
        (Some("session"), Some("always"), true),
        (Some("always"), Some("always"), true),
    ] {
        let mut lobby = Lobby::open().await;
        for (member, choice) in [(21, first), (22, second)] {
            if choice == Some("always") {
                lobby.quiet(member, "always").await;
            }
        }
        lobby.moves(20, Some(200));
        lobby.passes(DWELL).await;
        assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#200>"]);
        for (member, choice) in [(21, first), (22, second)] {
            lobby.moves(member, Some(200));
            if choice == Some("session") {
                lobby.quiet(member, "session").await;
            }
        }
        lobby.passes(EDIT).await;
        let together = lobby.cards(&Method::PATCH).pop().expect("three in voice");
        assert!(
            together.starts_with("**Open Lobby · 3 in voice**"),
            "{first:?}/{second:?}: {together}"
        );

        lobby.moves(20, None);
        lobby.passes(EDIT).await;
        lobby.passes(EDIT).await;
        let after = lobby.cards(&Method::PATCH).pop().expect("two in voice");
        assert_eq!(
            after.starts_with("**Closed"),
            closes,
            "{first:?}/{second:?}: {after}"
        );
        assert_eq!(
            after.starts_with("**Open Lobby · 2 in voice**"),
            !closes,
            "{first:?}/{second:?}: {after}"
        );
        lobby.close().await;
    }
}

#[tokio::test]
async fn lone_guests_ignores_the_starter_and_incomplete_rooms() {
    // Starter present: neither looked up nor closed by lone-guest handling even if quiet.
    let mut lobby = Lobby::open().await;
    lobby.moves(20, Some(200));
    lobby.passes(DWELL).await;
    assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#200>"]);
    assert!(lobby.service.state().lone_guests().is_empty());
    lobby.service.state().quiet.insert(20, 200);
    lobby.passes(EDIT).await;
    assert!(lobby.service.state().cards[&200].card.closed.is_none());
    lobby.moves(21, Some(200));
    lobby.quiet(21, "session").await;
    assert!(lobby.service.state().lone_guests().is_empty());
    lobby.passes(EDIT).await;
    assert!(lobby.service.state().cards[&200].card.closed.is_none());
    lobby.close().await;

    // Incomplete room observation: keep open while an unidentified member is in the room.
    let mut lobby = Lobby::open().await;
    lobby.moves(20, Some(200));
    lobby.passes(DWELL).await;
    assert_eq!(rooms(&lobby.cards(&Method::POST)), ["<#200>"]);
    lobby.moves(21, Some(200));
    lobby.quiet(21, "session").await;
    lobby.observe(&unknown_voice_event(29, Some(200)));
    lobby.moves(20, None);
    assert!(lobby.service.state().rooms[&200].unknown);
    assert!(lobby.service.state().lone_guests().is_empty());
    lobby.passes(EDIT).await;
    lobby.passes(EDIT).await;
    assert!(lobby.service.state().cards[&200].card.closed.is_none());
    if let Some(patch) = lobby.cards(&Method::PATCH).pop() {
        assert!(!patch.starts_with("**Closed"), "{patch}");
    }

    // Once the unidentified member leaves, the lone quiet guest closes the card.
    lobby.observe(&unknown_voice_event(29, None));
    assert!(!lobby.service.state().rooms[&200].unknown);
    lobby.passes(EDIT).await;
    lobby.passes(EDIT).await;
    let closed = lobby.cards(&Method::PATCH).pop().expect("closed card");
    assert!(closed.starts_with("**Closed"), "{closed}");
    lobby.close().await;
}
