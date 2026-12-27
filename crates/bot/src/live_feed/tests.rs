use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

use twilight_model::gateway::{event::Event, payload::incoming::GuildCreate};

use super::*;
use crate::voice_snapshot::new_shared_cache;

const GUILD: Snowflake = 100;
const OPEN_ROOM: &str = "200";
const STAFF_ROOM: &str = "201";
const VIEW: &str = "1024";

/// Two rooms. Everyone sees one; role 300 and the owner see the other. Discord
/// says the server has five members but this first frame lists only two.
fn guild() -> Value {
    let mut guild: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/voice_guild.json")).unwrap();
    guild["member_count"] = json!(5);
    guild["owner_id"] = json!("1");
    let role = |id: &str, name: &str, permissions: &str| {
        let mut role = guild["roles"][0].clone();
        role["id"] = json!(id);
        role["name"] = json!(name);
        role["permissions"] = json!(permissions);
        role
    };
    let roles = json!([
        role("100", "everyone", VIEW),
        role("300", "Staff", "0"),
        role("301", "Prospect", "0"),
        role("302", "Member", "0"),
    ]);
    let mut staff = guild["channels"][0].clone();
    staff["id"] = json!(STAFF_ROOM);
    staff["name"] = json!("staff");
    staff["permission_overwrites"] = json!([
        { "id": "100", "type": 0, "allow": "0", "deny": VIEW },
        { "id": "300", "type": 0, "allow": VIEW, "deny": "0" },
    ]);
    guild["roles"] = roles;
    guild["channels"].as_array_mut().unwrap().push(staff);
    guild["members"] = json!([member(999, true, &[]), member(2, false, &["300", "302"])]);
    guild["voice_states"] = json!([voice(2, STAFF_ROOM), voice(999, OPEN_ROOM)]);
    guild
}

fn create(guild: Value) -> Event {
    Event::GuildCreate(Box::new(GuildCreate::Available(
        serde_json::from_value(guild).unwrap(),
    )))
}

fn member(id: u64, bot: bool, roles: &[&str]) -> Value {
    json!({
        "user": { "id": id.to_string(), "username": "fixture", "discriminator": "0", "bot": bot },
        "roles": roles, "deaf": false, "mute": false, "flags": 0,
        "joined_at": "2026-09-30T00:00:00.000000+00:00",
    })
}

fn voice(id: u64, room: &str) -> Value {
    json!({
        "guild_id": GUILD.to_string(), "user_id": id.to_string(), "channel_id": room,
        "session_id": "fixture", "deaf": false, "mute": false, "self_deaf": false,
        "self_mute": false, "self_video": false, "suppress": false,
    })
}

/// Discord's answer to the member list request.
fn everyone(guild: &str) -> Event {
    Event::MemberChunk(
        serde_json::from_value(json!({
            "guild_id": guild, "chunk_index": 0, "chunk_count": 1, "not_found": [],
            "members": [
                member(1, false, &["302"]), member(2, false, &["300", "302"]),
                member(3, false, &["301"]), member(4, false, &[]), member(999, true, &[]),
            ],
        }))
        .unwrap(),
    )
}

fn feed(cache: Arc<SharedCache>, gateway: GatewayState) -> LiveFeed {
    LiveFeed {
        guild: GUILD,
        home_rank_role_ids: None,
        cache,
        clock: VoiceOccupancyClock::new(),
        gateway: Arc::new(RwLock::new(gateway)),
        transport: LiveTransport::new(
            "https://site.example",
            "fixture",
            Secret::new("fixture".into()),
        )
        .unwrap(),
        rest: ActionExecutor::with_proxy("fixture".into(), Some("http://127.0.0.1:9".into()))
            .unwrap(),
        pool: sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:9/unused")
            .unwrap(),
        lookups: watch::Sender::default(),
    }
}

fn state(feed: &LiveFeed) -> Option<Value> {
    Some(serde_json::from_slice(&feed.observe()?).unwrap())
}

/// The raid history was read, and it leaves nobody out.
fn no_raids(feed: &LiveFeed) {
    feed.lookups
        .send_modify(|lookups| lookups.raid_windows = Some(Dated(Instant::now(), Vec::new())));
}

fn room<'a>(state: &'a Value, id: &str) -> &'a Value {
    let rooms = state["voice"]["rooms"].as_array().unwrap();
    rooms.iter().find(|room| room["channel_id"] == id).unwrap()
}

#[tokio::test]
async fn posts_rooms_with_their_viewers_and_counts_only_once_every_member_is_listed() {
    let cache = new_shared_cache();
    let feed = feed(Arc::clone(&cache), GatewayState::Connected);
    assert!(state(&feed).is_none());

    cache.update(&create(guild()));
    feed.lookups
        .send_modify(|lookups| lookups.online = Some(Dated(Instant::now(), 3)));
    let first = state(&feed).unwrap();
    assert_eq!(first["v"], 2);
    assert_eq!(first["guild_id"], "100");
    // The bot in the open room is not a person.
    assert_eq!(first["voice"]["total_in_voice"], 1);
    assert_eq!(room(&first, OPEN_ROOM)["member_ids"], json!([]));
    assert!(room(&first, OPEN_ROOM).get("viewer_ids").is_none());
    assert_eq!(room(&first, STAFF_ROOM)["member_ids"], json!(["2"]));
    assert_eq!(room(&first, STAFF_ROOM)["viewer_ids"], json!(["2"]));
    assert_eq!(
        first["counts"],
        json!({ "members": null, "online": null, "ranks": null })
    );

    cache.update(&everyone("100"));
    let full = state(&feed).unwrap();
    // The owner sees every room.
    assert_eq!(room(&full, STAFF_ROOM)["viewer_ids"], json!(["1", "2"]));
    // Unread raid history could still leave accounts out of these counts.
    assert_eq!(
        full["counts"],
        json!({ "members": null, "online": 2, "ranks": null })
    );
    no_raids(&feed);
    assert_eq!(
        state(&feed).unwrap()["counts"],
        json!({ "members": 4, "online": 2, "ranks": { "prospect": 1, "member": 2 } })
    );
}

/// The same server with the home server's ID, whose rank roles are set by ID.
fn home_feed(fixture: &Value) -> (Arc<SharedCache>, LiveFeed) {
    let home = fixture
        .to_string()
        .replace(&format!("\"{GUILD}\""), &format!("\"{LIVE_GUILD_ID}\""));
    let cache = new_shared_cache();
    cache.update(&create(serde_json::from_str(&home).unwrap()));
    cache.update(&everyone(LIVE_GUILD_ID));
    let mut feed = feed(Arc::clone(&cache), GatewayState::Connected);
    feed.guild = LIVE_GUILD_ID.parse().unwrap();
    feed.home_rank_role_ids = Some("prospect=301,member=302".into());
    no_raids(&feed);
    (cache, feed)
}

#[tokio::test]
async fn home_ranks_are_unknown_while_a_configured_role_is_missing_or_managed() {
    let unknown = json!({ "members": 4, "online": null, "ranks": null });
    let (cache, feed) = home_feed(&guild());
    assert_eq!(
        state(&feed).unwrap()["counts"],
        json!({ "members": 4, "online": null, "ranks": { "prospect": 1, "member": 2 } })
    );
    cache.update(&Event::RoleDelete(
        serde_json::from_value(json!({ "guild_id": LIVE_GUILD_ID, "role_id": "302" })).unwrap(),
    ));
    assert_eq!(state(&feed).unwrap()["counts"], unknown);

    // A new role with the same name does not stand in for the configured one.
    let mut replaced = guild();
    replaced["roles"][3]["id"] = json!("303");
    let mut managed = guild();
    managed["roles"][3]["managed"] = json!(true);
    for unusable in [replaced, managed] {
        let (_, feed) = home_feed(&unusable);
        assert_eq!(state(&feed).unwrap()["counts"], unknown);
    }
}

#[tokio::test]
async fn a_room_that_shuts_out_one_member_or_role_lists_who_can_see_it() {
    let cache = new_shared_cache();
    let feed = feed(Arc::clone(&cache), GatewayState::Connected);
    let mut guild = guild();
    guild["channels"][0]["permission_overwrites"] = json!([
        { "id": "3", "type": 1, "allow": "0", "deny": VIEW },
        { "id": "300", "type": 0, "allow": "0", "deny": VIEW },
    ]);
    cache.update(&create(guild));
    // Members that Discord has not listed yet are not taken for viewers.
    let first = state(&feed).unwrap();
    assert_eq!(room(&first, OPEN_ROOM)["viewer_ids"], json!(["999"]));

    cache.update(&everyone("100"));
    let full = state(&feed).unwrap();
    assert_eq!(
        room(&full, OPEN_ROOM)["viewer_ids"],
        json!(["1", "4", "999"])
    );
}

#[tokio::test]
async fn says_nothing_after_a_missed_event_until_discord_sends_the_server_again() {
    let cache = new_shared_cache();
    let feed = feed(Arc::clone(&cache), GatewayState::Connected);
    cache.update(&create(guild()));
    assert!(state(&feed).is_some());

    cache.break_voice_continuity();
    cache.update(&everyone("100"));
    assert!(state(&feed).is_none());

    let generation = cache.voice_generation();
    cache.update(&create(guild()));
    cache.confirm_voice_snapshot(GUILD, generation);
    assert!(state(&feed).is_some());
}

#[tokio::test]
async fn says_nothing_while_disconnected_and_drops_a_lookup_that_is_too_old() {
    let cache = new_shared_cache();
    let feed = feed(Arc::clone(&cache), GatewayState::Armed);
    cache.update(&create(guild()));
    cache.update(&everyone("100"));
    no_raids(&feed);
    assert!(state(&feed).is_none());

    *feed.gateway.write().await = GatewayState::Connected;
    let stale = Instant::now() - LOOKUP_MAX_AGE;
    feed.lookups
        .send_modify(|lookups| lookups.online = Some(Dated(stale, 3)));
    let counts = state(&feed).unwrap()["counts"].clone();
    assert_eq!(counts["members"], 4);
    assert_eq!(counts["online"], Value::Null);
}

#[tokio::test]
async fn only_shown_changes_wake_the_feed_and_scheduled_events_are_counted_apart() {
    let cache = new_shared_cache();
    let mut changes = cache.site_changes();
    cache.update(&create(guild()));
    assert!(changes.has_changed().unwrap());
    assert_eq!(*changes.borrow_and_update(), 0);

    let removed = serde_json::from_value(json!({
        "id": "700", "guild_id": "100", "channel_id": null, "creator_id": null, "creator": null,
        "description": null, "entity_id": null, "entity_metadata": { "location": "fixture" },
        "entity_type": 3, "image": null, "name": "fixture", "privacy_level": 2,
        "scheduled_end_time": "2026-12-25T01:00:00+00:00",
        "scheduled_start_time": "2026-12-25T00:00:00+00:00", "status": 1, "user_count": 0,
    }))
    .unwrap();
    cache.update(&Event::GuildScheduledEventDelete(Box::new(removed)));
    assert!(changes.has_changed().unwrap());
    assert_eq!(*changes.borrow_and_update(), 1);

    // Messages never reach the site.
    cache.update(&Event::GatewayHeartbeatAck);
    assert!(!changes.has_changed().unwrap());
}

#[tokio::test(start_paused = true)]
async fn retries_with_the_newest_state_then_posts_changes_and_heartbeats() {
    let (changes, receiver) = watch::channel(0);
    let lookups = watch::Sender::<Lookups>::default();
    let state = changes.subscribe();
    let sent = Mutex::new(Vec::new());
    let attempts = AtomicUsize::new(0);
    let started = Instant::now();
    let run = drive(
        receiver,
        lookups.subscribe(),
        || Some(state.borrow().to_string().into_bytes()),
        |body| {
            sent.lock().unwrap().push((
                started.elapsed().as_millis(),
                String::from_utf8(body).unwrap(),
            ));
            std::future::ready(if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                changes.send_replace(7);
                Delivery::Retry
            } else {
                Delivery::Accepted
            })
        },
    );
    let edit = async {
        sleep(Duration::from_secs(5)).await;
        changes.send_replace(8);
        sleep(Duration::from_secs(12)).await;
    };
    tokio::select! { () = run => unreachable!("the feed keeps running"), () = edit => {} }
    let sent = sent.into_inner().unwrap();
    let expected = [(0, "0"), (1_000, "7"), (5_100, "8"), (15_100, "8")];
    assert_eq!(
        sent,
        expected.map(|(at, body)| (at, body.to_owned())).to_vec()
    );
}

#[tokio::test(start_paused = true)]
async fn slow_posts_still_start_every_ten_seconds() {
    let changes = watch::Sender::new(0);
    let lookups = watch::Sender::<Lookups>::default();
    let starts = Mutex::new(Vec::new());
    let began = Instant::now();
    let run = drive(
        changes.subscribe(),
        lookups.subscribe(),
        || Some(Vec::new()),
        |_| {
            starts.lock().unwrap().push(began.elapsed().as_secs());
            async {
                sleep(Duration::from_secs(4)).await;
                Delivery::Accepted
            }
        },
    );
    assert!(timeout(Duration::from_secs(25), run).await.is_err());
    assert_eq!(starts.into_inner().unwrap(), [0, 10, 20]);
}
