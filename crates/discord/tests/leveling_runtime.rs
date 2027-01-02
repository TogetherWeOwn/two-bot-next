#![cfg(feature = "db")]
//! Gateway + interaction integration uses agent-testdb/CI and mock Discord only.
#[allow(dead_code)]
mod common;

#[path = "support/deferred_capture_compat.rs"]
mod deferred_capture_compat;
use deferred_capture_compat::Healthy;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use twilight_model::{application::interaction::Interaction, gateway::event::Event};
use two_bot_core::{
    leveling::{leaderboard_reply_for_season, rank_text, season_id_for_ms, LevelRoleReward},
    leveling_store as store, HandlerId, MemStore, OnboardingGates, OnboardingMode,
};
use two_bot_discord::{
    pipeline::MessageEligibility, website_hides::WebsiteHides, ActionExecutor, LevelingRuntime,
    OrderedLevelingPipeline,
};
use two_bot_testsupport::{website_answering, TestDatabase};

const GUILD: u64 = 1545644954272137297;
const MEMBER: u64 = 100000000000000001;
const ROLE: &str = "200000000000000001";
const CHANNEL: u64 = 300000000000000001;

fn at(seconds: i64) -> String {
    two_bot_core::format_iso_millis(1_786_771_200_000 + seconds * 1000)
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as i64
}
fn user(id: u64) -> Value {
    json!({"id":id.to_string(),"username":"username","global_name":"Global name","discriminator":"0","avatar":null,"bot":false})
}
fn member() -> Value {
    json!({"user":user(MEMBER),"roles":[],"joined_at":null,"deaf":false,"mute":false,"pending":false,"flags":0,"permissions":"0"})
}
fn runtime(pool: PgPool, mock: &MockRest, mode: OnboardingMode) -> LevelingRuntime {
    LevelingRuntime::new(
        pool,
        Arc::new(
            ActionExecutor::with_proxy("mock-only-token".into(), Some(mock.origin())).unwrap(),
        ),
        GUILD,
        OnboardingGates {
            mode,
            dry_run: false,
        },
    )
    .with_website(WebsiteHides::new(two_bot_testsupport::confirming_website()))
}
fn message(seconds: i64) -> Event {
    Event::MessageCreate(Box::new(serde_json::from_value(json!({
        "id":(4_000_000_000_000_000_000_u64 + seconds as u64).to_string(),"guild_id":GUILD.to_string(),"channel_id":CHANNEL.to_string(),"author":user(MEMBER),"content":"hello there","timestamp":at(seconds).replace('Z', "+00:00"),"edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0,"components":[]
    })).unwrap()))
}
fn voice(channel: Option<u64>) -> Event {
    Event::VoiceStateUpdate(Box::new(serde_json::from_value(json!({
        "guild_id":GUILD.to_string(),"channel_id":channel.map(|c|c.to_string()),"user_id":MEMBER.to_string(),"member":member(),"session_id":"mock-voice","deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_stream":false,"self_video":false,"suppress":false
    })).unwrap()))
}
fn interaction(name: &str, target: bool) -> Interaction {
    let mut data = json!({"id":"1","name":name,"type":1,"options":[]});
    if target {
        data["options"] = json!([{"name":"member","type":6,"value":(MEMBER+1).to_string()}]);
        data["resolved"] = json!({"users":{(MEMBER+1).to_string():user(MEMBER+1)}});
        data["resolved"]["users"][&(MEMBER + 1).to_string()]["global_name"] = Value::Null;
    }
    serde_json::from_value(json!({"id":"7","application_id":"8","type":2,"token":"mock-callback","version":1,"attachment_size_limit":10485760,"guild_id":GUILD.to_string(),"member":member(),"locale":"en-US","data":data,"entitlements":[],"authorizing_integration_owners":{"0":GUILD.to_string()}})).unwrap()
}

struct TestDb {
    fixture: TestDatabase,
    pool: PgPool,
}
impl TestDb {
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("explicit DB test requires TWO_TEST_DATABASE_URL (test bootstrap only)");
        let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated test database; no credential fallback");
        let pool = fixture.pool().clone();
        sqlx::query(two_bot_testsupport::KNOWN_HIDES)
            .bind(GUILD.to_string())
            .execute(&pool)
            .await
            .expect("known website hides");
        Self { fixture, pool }
    }
    async fn seed(&self, xp: i64) {
        sqlx::query(
            "INSERT INTO member_levels (guild_id,member_id,xp,imported_xp,updated_at) VALUES ($1,$2,$3,$3,NOW())",
        )
        .bind(GUILD.to_string())
        .bind(MEMBER.to_string())
        .bind(xp)
        .execute(&self.pool)
        .await
        .unwrap();
        store::replace_role_rewards(
            &self.pool,
            &GUILD.to_string(),
            &[LevelRoleReward {
                level: 1,
                role_id: ROLE.into(),
            }],
        )
        .await
        .unwrap();
    }
    async fn close(self) {
        self.fixture.close().await.expect("drop test database");
    }
}

#[tokio::test]
async fn routed_rank_optional_member_and_fixed_public_top_ten_match_legacy() {
    let db = TestDb::new().await;
    let edit = || ScriptedResponse::json(200, json!({"id": "99"}));
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            edit(),
            ScriptedResponse::status(204),
            edit(),
            ScriptedResponse::status(204),
            edit(),
            ScriptedResponse::status(204),
            edit(),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy);
    runtime
        .handle_interaction(&interaction("rank", false), HandlerId::Rank)
        .await
        .unwrap();
    runtime
        .handle_interaction(&interaction("rank", true), HandlerId::Rank)
        .await
        .unwrap();
    runtime
        .handle_interaction(&interaction("leaderboard", false), HandlerId::Leaderboard)
        .await
        .unwrap();
    let season = season_id_for_ms(now_ms());
    for offset in 0..12_u64 {
        sqlx::query("INSERT INTO member_season_xp (guild_id,season_id,member_id,seasonal_xp,updated_at) VALUES ($1,$2,$3,$4,NOW())")
            .bind(GUILD.to_string())
            .bind(&season)
            .bind((MEMBER + offset).to_string())
            .bind(100_i64 + offset as i64)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    runtime
        .handle_interaction(&interaction("leaderboard", false), HandlerId::Leaderboard)
        .await
        .unwrap();
    let mut wrong_guild = interaction("rank", false);
    wrong_guild.guild_id = Some(twilight_model::id::Id::new(1234));
    assert!(!runtime
        .handle_interaction(&wrong_guild, HandlerId::Rank)
        .await
        .unwrap());
    assert!(!runtime
        .handle_interaction(&interaction("feed-list", false), HandlerId::FeedList)
        .await
        .unwrap());
    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        8,
        "one defer plus one completion edit per routed command"
    );
    let callbacks: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/callback"))
        .collect();
    let edits: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/messages/@original"))
        .collect();
    assert_eq!(callbacks.len(), 4, "one acknowledgement per command");
    assert_eq!(edits.len(), 4, "one completion edit per command");
    let defers: Vec<Value> = callbacks
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    for defer in &defers {
        assert_eq!(defer["type"], 5, "leveling acknowledges with a defer");
    }
    assert_eq!(defers[0]["data"]["flags"], 64, "rank defers ephemerally");
    assert_eq!(defers[1]["data"]["flags"], 64, "rank defers ephemerally");
    assert_ne!(
        defers[2]["data"]["flags"], 64,
        "leaderboard defers publicly"
    );
    assert_ne!(
        defers[3]["data"]["flags"], 64,
        "leaderboard defers publicly"
    );
    let body: Vec<Value> = edits
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(body[0]["content"], rank_text("Global name", 0, None, 0, 0));
    assert_eq!(body[1]["content"], rank_text("username", 0, None, 0, 0));
    assert_eq!(
        body[2]["content"],
        leaderboard_reply_for_season(&[], &season).content
    );
    assert_eq!(body[3]["allowed_mentions"]["parse"], json!([]));
    assert_eq!(
        body[3]["content"].as_str().unwrap().lines().count(),
        11,
        "no invented paging on the completed board"
    );
    assert!(callbacks
        .iter()
        .all(|r| r.path.starts_with("/api/v10/interactions/7/")));
    assert!(edits
        .iter()
        .all(|r| r.path == "/api/v10/webhooks/8/mock-callback/messages/@original"));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn boards_answer_unavailable_unless_the_website_confirms_the_stored_hides() {
    let db = TestDb::new().await;
    sqlx::query("INSERT INTO member_season_xp (guild_id,season_id,member_id,seasonal_xp,updated_at) VALUES ($1,$2,$3,100,NOW())")
        .bind(GUILD.to_string())
        .bind(season_id_for_ms(now_ms()))
        .bind(MEMBER.to_string())
        .execute(&db.pool)
        .await
        .unwrap();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "99"}))).await;
    let list = |list: Value| json!({ "list": list }).to_string();
    let stored = json!(two_bot_testsupport::KNOWN_LIST);
    let origins = [
        // The choices saved there are not the ones stored here.
        website_answering(200, list(Value::Null)),
        website_answering(200, list(json!("2026-12-19T00:00:00.000Z"))),
        website_answering(503, list(stored.clone())),
        website_answering(200, "<html>".into()),
        "http://127.0.0.1:9".into(),
        website_answering(200, list(stored)),
    ];
    for origin in &origins {
        let runtime = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)
            .with_website(WebsiteHides::new(origin));
        for (name, handler) in [
            ("rank", HandlerId::Rank),
            ("leaderboard", HandlerId::Leaderboard),
        ] {
            let answer = runtime
                .handle_interaction(&interaction(name, false), handler)
                .await;
            assert_eq!(answer.is_ok(), Some(origin) == origins.last(), "{name}");
        }
    }
    let replies: Vec<String> = mock
        .requests()
        .iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["content"].to_string())
        .collect();
    let (shown, withheld) = replies
        .split_last_chunk::<2>()
        .map(|(a, b)| (b, a))
        .unwrap();
    assert_eq!(withheld.len(), 10);
    for reply in withheld {
        assert_eq!(reply, "\"Ranks are currently unavailable.\"");
    }
    assert!(shown[1].contains(&MEMBER.to_string()), "{shown:?}");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn ordered_gateway_concurrent_sources_award_once_and_read_back_rewards() {
    let db = TestDb::new().await;
    db.seed(90).await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"roles":[]})),
            ScriptedResponse::status(204),
            // The message comes back, and its role is already there.
            ScriptedResponse::json(200, json!({"roles":[ROLE]})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let pipeline = OrderedLevelingPipeline::new(
        MemStore::new(),
        Some(runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)),
    );
    pipeline
        .handle_at(&voice(Some(CHANNEL)), &at(0), MessageEligibility::default())
        .await
        .unwrap();
    let msg = message(120);
    let leave = voice(None);
    let instant = at(120);
    let (message_award, voice_award) = tokio::join!(
        pipeline.handle_at(&msg, &instant, MessageEligibility::default()),
        pipeline.handle_at(&leave, &instant, MessageEligibility::default())
    );
    let message_award = message_award.unwrap();
    let voice_award = voice_award.unwrap();
    assert_eq!(message_award[0].awarded, 15);
    assert_eq!(voice_award[0].awarded, 10);
    assert_eq!(
        usize::from(message_award[0].leveled_up) + usize::from(voice_award[0].leveled_up),
        1
    );
    assert_eq!(
        pipeline
            .handle_at(&msg, &at(120), MessageEligibility::default())
            .await
            .unwrap()[0]
            .awarded,
        0
    );
    assert!(pipeline
        .handle_at(&leave, &at(120), MessageEligibility::default())
        .await
        .unwrap()
        .is_empty());
    let profile = store::profile(&db.pool, &GUILD.to_string(), &MEMBER.to_string())
        .await
        .unwrap();
    assert_eq!(
        (
            profile.xp,
            profile.message_xp,
            profile.voice_xp,
            profile.imported_xp
        ),
        (115, 15, 10, 90)
    );
    let awards: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM xp_awards")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(awards, 2);
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "PUT");
    assert!(requests[1].path.ends_with(&format!("/roles/{ROLE}")));
    assert_eq!(requests[2].method, "GET");
    let ladder = store::role_rewards(&db.pool, &GUILD.to_string())
        .await
        .unwrap();
    assert!(two_bot_core::leveling::plan_reward_roles(
        profile.level,
        &ladder,
        &[ROLE.into()],
        true,
        false
    )
    .unwrap()
    .grant
    .is_empty());
    mock.shutdown().await;
    db.close().await;
}

/// The store would ignore it, so it neither waits for the member's award lock nor
/// reports a saved award.
#[tokio::test]
async fn a_message_in_cooldown_skips_the_award_transaction() {
    const LONG: &str = "a message that can earn";
    let db = TestDb::new().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let start = || {
        let bot = OrderedLevelingPipeline::new(
            MemStore::new(),
            Some(runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)),
        );
        bot.set_message_content_delivered(true);
        bot
    };
    let (bot, restarted) = (start(), start());
    let lock = || async {
        let mut other = db.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || ':' || $2, 0))")
            .bind(GUILD.to_string())
            .bind(MEMBER.to_string())
            .execute(&mut *other)
            .await
            .unwrap();
        other
    };
    async fn send(
        bot: &OrderedLevelingPipeline<MemStore>,
        seconds: i64,
        content: &str,
    ) -> Vec<u64> {
        let (mut event, at) = (message(seconds), at(seconds));
        if let Event::MessageCreate(message) = &mut event {
            message.content = content.into();
        }
        let sent = bot.handle_at(&event, &at, MessageEligibility::default());
        let awards = tokio::time::timeout(std::time::Duration::from_secs(5), sent)
            .await
            .expect("a message in cooldown takes no award lock")
            .unwrap();
        awards.iter().map(|award| award.awarded).collect()
    }

    assert_eq!(send(&bot, 0, LONG).await, [15]);
    // It can be the first message again, so the store decides.
    assert_eq!(send(&bot, 0, LONG).await, [0]);
    // A bot that has just started learns of the cooldown from the store.
    assert_eq!(send(&restarted, 1, LONG).await, [0]);
    let locked = lock().await;
    for (bot, seconds) in [(&bot, 1), (&bot, 59), (&restarted, 2), (&restarted, 59)] {
        assert!(send(bot, seconds, LONG).await.is_empty());
    }
    locked.rollback().await.unwrap();

    // A short message earns nothing and starts the cooldown again.
    assert_eq!(send(&bot, 60, "hi").await, [0]);
    let locked = lock().await;
    assert!(send(&bot, 61, LONG).await.is_empty());
    assert!(send(&bot, 119, LONG).await.is_empty());
    locked.rollback().await.unwrap();
    assert_eq!(send(&bot, 120, LONG).await, [15]);

    drop((bot, restarted));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn eligibility_unknown_duration_reconnect_and_session_mode_are_preserved() {
    let db = TestDb::new().await;
    db.seed(90).await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let pipeline = OrderedLevelingPipeline::new(
        MemStore::new(),
        Some(runtime(db.pool.clone(), &mock, OnboardingMode::Session)),
    );
    for eligibility in [
        MessageEligibility {
            capture_only: true,
            is_staff_automation: false,
        },
        MessageEligibility {
            capture_only: false,
            is_staff_automation: true,
        },
    ] {
        assert!(pipeline
            .handle_at(&message(0), &at(0), eligibility)
            .await
            .unwrap()
            .is_empty());
    }
    let mut bot = message(0);
    if let Event::MessageCreate(m) = &mut bot {
        m.author.bot = true;
    }
    let mut webhook = message(0);
    if let Event::MessageCreate(m) = &mut webhook {
        m.webhook_id = Some(twilight_model::id::Id::new(7777));
    }
    let mut dm = message(0);
    if let Event::MessageCreate(m) = &mut dm {
        m.guild_id = None;
    }
    for event in [bot, webhook, dm] {
        assert!(pipeline
            .handle_at(&event, &at(0), MessageEligibility::default())
            .await
            .unwrap()
            .is_empty());
    }
    pipeline
        .handle_at(&voice(Some(CHANNEL)), &at(0), MessageEligibility::default())
        .await
        .unwrap();
    pipeline.handle(&Event::Resumed).await.unwrap();
    assert!(pipeline
        .handle_at(&voice(None), &at(600), MessageEligibility::default())
        .await
        .unwrap()
        .is_empty());
    let award = pipeline
        .handle_at(&message(600), &at(600), MessageEligibility::default())
        .await
        .unwrap();
    assert!(award[0].leveled_up);
    assert_eq!(award[0].awarded, 15);
    assert!(mock.requests().is_empty());
    let profile = store::profile(&db.pool, &GUILD.to_string(), &MEMBER.to_string())
        .await
        .unwrap();
    assert_eq!(profile.voice_xp, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn dry_run_and_guild_fence_preserve_xp_without_private_interaction_dispatch() {
    let db = TestDb::new().await;
    db.seed(90).await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let runtime = LevelingRuntime::new(
        db.pool.clone(),
        Arc::new(
            ActionExecutor::with_proxy("mock-only-token".into(), Some(mock.origin())).unwrap(),
        ),
        GUILD,
        OnboardingGates {
            mode: OnboardingMode::Legacy,
            dry_run: true,
        },
    );
    let pipeline = OrderedLevelingPipeline::new(MemStore::new(), Some(runtime));
    let mut wrong_guild = message(0);
    if let Event::MessageCreate(m) = &mut wrong_guild {
        m.guild_id = Some(twilight_model::id::Id::new(1234));
    }
    assert!(pipeline.handle(&wrong_guild).await.unwrap().is_empty());
    let awards = pipeline.handle(&message(0)).await.unwrap();
    assert_eq!(awards[0].awarded, 15);
    assert!(awards[0].leveled_up);
    assert!(mock.requests().is_empty());
    let event = Event::InteractionCreate(Box::new(
        twilight_model::gateway::payload::incoming::InteractionCreate(interaction("rank", false)),
    ));
    assert!(pipeline.handle(&event).await.unwrap().is_empty());
    assert!(mock.requests().is_empty());
    let profile = store::profile(&db.pool, &GUILD.to_string(), &MEMBER.to_string())
        .await
        .unwrap();
    assert_eq!(profile.xp, 105);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn gateway_reward_and_interaction_executor_errors_propagate() {
    let db = TestDb::new().await;
    db.seed(90).await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(403)).await;
    let pipeline = OrderedLevelingPipeline::new(
        MemStore::new(),
        Some(runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)),
    );
    let error = pipeline
        .handle_at(&message(0), &at(0), MessageEligibility::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "leveling role application failed after the XP award committed: role application Discord operation failed"
    );
    assert_eq!(error.committed_awards().len(), 1);
    assert!(error.committed_awards()[0].leveled_up);
    let runtime = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy);
    assert!(runtime
        .handle_interaction(&interaction("rank", false), HandlerId::Rank)
        .await
        .is_err());
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
    db.close().await;
}

/// Gateway voice capture: a human join inserts one
/// `voice_session_started` fact keyed `voice-start:{session_key}`, the leave
/// inserts one honestly-measured `voice_session_ended` fact (330 s for the
/// 5.5-minute session) carrying `sessionKey`, `startedAt`,
/// `durationSeconds` and `startKnown:true`, and a redelivered join at the
/// original stamp dedupes to zero inserts.
#[tokio::test]
async fn community_voice_fact_capture_round_trip() {
    let db = TestDb::new().await;
    let pipeline = OrderedLevelingPipeline::new(MemStore::new(), None);
    pipeline.enable_community_facts(db.pool.clone()).healthy();
    const VOICE_CHANNEL: u64 = 300000000000000002;

    let requests = pipeline
        .collect_at(
            &voice(Some(VOICE_CHANNEL)),
            &at(10),
            MessageEligibility::default(),
        )
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 1);
    let (session_key, metadata): (String, String) = sqlx::query_as(
        "SELECT source_event_id, metadata FROM community_facts WHERE guild_id = $1 AND event_type = 'voice_session_started'",
    )
    .bind(GUILD.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        session_key.starts_with(&format!("{GUILD}:{MEMBER}:")),
        "session key binds guild and member"
    );
    assert!(
        session_key.ends_with(&format!(":{VOICE_CHANNEL}")),
        "session key binds channel"
    );
    assert!(
        metadata.contains(&format!("\"sessionKey\":\"{session_key}\"")),
        "start carries its session key"
    );

    let requests = pipeline
        .collect_at(&voice(None), &at(340), MessageEligibility::default())
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 1);

    let requests = pipeline
        .collect_at(
            &voice(Some(VOICE_CHANNEL)),
            &at(10),
            MessageEligibility::default(),
        )
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 0);
    let row: (String, String, String) = sqlx::query_as(
        "SELECT event_type, source_event_id, metadata FROM community_facts WHERE guild_id = $1 AND event_type = 'voice_session_ended'",
    )
    .bind(GUILD.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.1, session_key, "end reuses the start's session key");
    for field in [
        format!("\"sessionKey\":\"{session_key}\"").as_str(),
        "\"durationSeconds\":330",
        "\"startKnown\":true",
    ] {
        assert!(row.2.contains(field), "end carries expected field");
    }

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM community_facts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 2, "one start plus one end, no double row");
    db.close().await;
}

/// Gateway `MessageCreate` capture: a human message inserts one
/// `message_created` fact with its classifier verdict, a duplicate delivery
/// inserts nothing, a bot message is captured as `bot` while queuing no
/// award, and a DM inserts nothing.
#[tokio::test]
async fn community_message_fact_capture_round_trip() {
    let db = TestDb::new().await;
    let pipeline = OrderedLevelingPipeline::new(MemStore::new(), None);
    pipeline.enable_community_facts(db.pool.clone()).healthy();

    let requests = pipeline
        .collect_at(&message(10), &at(10), MessageEligibility::default())
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 1);
    let row: (String, String) =
        sqlx::query_as("SELECT classification, metadata FROM community_facts WHERE guild_id = $1")
            .bind(GUILD.to_string())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.0, "eligible_human");
    assert!(row.1.contains("\"channelClass\""), "channel class travels");
    assert!(!row.1.contains("hello there"), "no message content stored");

    let requests = pipeline
        .collect_at(&message(10), &at(10), MessageEligibility::default())
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 0);

    let mut bot = message(11);
    if let Event::MessageCreate(m) = &mut bot {
        m.author.bot = true;
    }
    let requests = pipeline
        .collect_at(&bot, &at(11), MessageEligibility::default())
        .healthy();
    assert!(requests.is_empty(), "bots never funnel-count");
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 1);

    let mut dm = message(12);
    if let Event::MessageCreate(m) = &mut dm {
        m.guild_id = None;
    }
    let requests = pipeline
        .collect_at(&dm, &at(12), MessageEligibility::default())
        .healthy();
    pipeline.drain(requests).await.unwrap();
    assert_eq!(pipeline.drain_facts().await.unwrap(), 0);

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM community_facts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 2, "human plus bot rows, no double row, no DM row");
    let bot_class: String =
        sqlx::query_scalar("SELECT classification FROM community_facts WHERE source_event_id = $1")
            .bind((4_000_000_000_000_000_000_u64 + 11).to_string())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(bot_class, "bot");
    db.close().await;
}

const FOREIGN_GUILD: u64 = 1111111111111111111;

async fn leveling_row_counts(pool: &PgPool, guild: u64) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM member_levels WHERE guild_id = $1),
                (SELECT COUNT(*) FROM xp_awards WHERE guild_id = $1)",
    )
    .bind(guild.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn total_leveling_rows(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM member_levels),
                (SELECT COUNT(*) FROM xp_awards)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn foreign_interaction(name: &str, target: bool) -> Interaction {
    let mut interaction = interaction(name, target);
    interaction.guild_id = Some(twilight_model::id::Id::new(FOREIGN_GUILD));
    interaction
}

fn foreign_message(seconds: i64) -> Event {
    let mut event = message(seconds);
    if let Event::MessageCreate(m) = &mut event {
        m.guild_id = Some(twilight_model::id::Id::new(FOREIGN_GUILD));
    }
    event
}

fn foreign_voice(channel: Option<u64>) -> Event {
    let mut event = voice(channel);
    if let Event::VoiceStateUpdate(v) = &mut event {
        v.guild_id = Some(twilight_model::id::Id::new(FOREIGN_GUILD));
    }
    event
}

#[tokio::test]
async fn foreign_guild_rank_and_leaderboard_leave_zero_rows_and_no_reply() {
    let db = TestDb::new().await;
    let edit = || ScriptedResponse::json(200, json!({"id": "99"}));
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            edit(),
            ScriptedResponse::status(204),
            edit(),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy);

    for (interaction, handler) in [
        (foreign_interaction("rank", false), HandlerId::Rank),
        (foreign_interaction("rank", true), HandlerId::Rank),
        (
            foreign_interaction("leaderboard", false),
            HandlerId::Leaderboard,
        ),
    ] {
        assert!(
            !runtime
                .handle_interaction(&interaction, handler)
                .await
                .unwrap(),
            "foreign-guild interaction must not be handled"
        );
    }
    let mut guildless = interaction("rank", false);
    guildless.guild_id = None;
    assert!(!runtime
        .handle_interaction(&guildless, HandlerId::Rank)
        .await
        .unwrap());
    assert!(
        mock.requests().is_empty(),
        "foreign-guild interactions send no reply"
    );
    assert_eq!(leveling_row_counts(&db.pool, FOREIGN_GUILD).await, (0, 0));
    assert_eq!(
        total_leveling_rows(&db.pool).await,
        (0, 0),
        "foreign-guild interactions leave zero member_levels/xp_awards rows"
    );

    assert!(runtime
        .handle_interaction(&interaction("rank", false), HandlerId::Rank)
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&interaction("leaderboard", false), HandlerId::Leaderboard)
        .await
        .unwrap());
    assert_eq!(
        mock.requests().len(),
        4,
        "one defer plus one completion edit per own-guild command"
    );
    assert_eq!(leveling_row_counts(&db.pool, GUILD).await, (0, 0));
    assert_eq!(total_leveling_rows(&db.pool).await, (0, 0));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn foreign_guild_message_and_voice_xp_leave_zero_rows_own_guild_writes() {
    let db = TestDb::new().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let pipeline = OrderedLevelingPipeline::new(
        MemStore::new(),
        Some(runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)),
    );

    assert!(pipeline
        .handle_at(&foreign_message(0), &at(0), MessageEligibility::default())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        total_leveling_rows(&db.pool).await,
        (0, 0),
        "foreign-guild message leaves zero rows"
    );

    pipeline
        .handle_at(
            &foreign_voice(Some(CHANNEL)),
            &at(60),
            MessageEligibility::default(),
        )
        .await
        .unwrap();
    assert!(pipeline
        .handle_at(
            &foreign_voice(None),
            &at(660),
            MessageEligibility::default()
        )
        .await
        .unwrap()
        .is_empty());
    assert_eq!(leveling_row_counts(&db.pool, FOREIGN_GUILD).await, (0, 0));
    assert_eq!(
        total_leveling_rows(&db.pool).await,
        (0, 0),
        "foreign-guild voice session leaves zero rows"
    );

    let message_awards = pipeline
        .handle_at(&message(1200), &at(1200), MessageEligibility::default())
        .await
        .unwrap();
    assert_eq!(message_awards.len(), 1);
    assert_eq!(message_awards[0].awarded, 15);
    pipeline
        .handle_at(
            &voice(Some(CHANNEL)),
            &at(1300),
            MessageEligibility::default(),
        )
        .await
        .unwrap();
    let voice_awards = pipeline
        .handle_at(&voice(None), &at(1900), MessageEligibility::default())
        .await
        .unwrap();
    assert_eq!(voice_awards.len(), 1);
    assert_eq!(voice_awards[0].awarded, 50);
    assert_eq!(leveling_row_counts(&db.pool, GUILD).await, (1, 2));
    assert_eq!(total_leveling_rows(&db.pool).await, (1, 2));
    let own_xp: i64 = sqlx::query_scalar("SELECT xp FROM member_levels WHERE guild_id = $1")
        .bind(GUILD.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(own_xp, 65);

    assert!(pipeline
        .handle_at(
            &foreign_message(2000),
            &at(2000),
            MessageEligibility::default()
        )
        .await
        .unwrap()
        .is_empty());
    pipeline
        .handle_at(
            &foreign_voice(Some(CHANNEL)),
            &at(2100),
            MessageEligibility::default(),
        )
        .await
        .unwrap();
    assert!(pipeline
        .handle_at(
            &foreign_voice(None),
            &at(2700),
            MessageEligibility::default()
        )
        .await
        .unwrap()
        .is_empty());
    assert_eq!(leveling_row_counts(&db.pool, FOREIGN_GUILD).await, (0, 0));
    assert_eq!(total_leveling_rows(&db.pool).await, (1, 2));
    let own_xp_after: i64 = sqlx::query_scalar("SELECT xp FROM member_levels WHERE guild_id = $1")
        .bind(GUILD.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(own_xp_after, own_xp);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn spark_board_and_rank_apply_visibility_before_rendering() {
    use twilight_model::application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        InteractionData,
    };
    let db = TestDb::new().await;
    use two_bot_core::voice_seeding_store::{set_leaderboard_opt_out, HideSource};
    let at = "2026-11-29T00:00:00.000Z";
    sqlx::raw_sql(include_str!("fixtures/spark_leaderboard.sql"))
        .execute(&db.pool)
        .await
        .unwrap();
    let success = || {
        [
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({"id": "99"})),
        ]
    };
    let mock = MockRest::start(
        (0..6).flat_map(|_| success()).collect(),
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy);
    let rank = interaction("rank", false);
    let mut board = interaction("leaderboard", false);
    let Some(InteractionData::ApplicationCommand(options)) = &mut board.data else {
        unreachable!("board command fixture");
    };
    options.options.push(CommandDataOption {
        name: "board".to_owned(),
        value: CommandOptionValue::String("sparks".to_owned()),
    });
    for hidden in [false, true, false] {
        set_leaderboard_opt_out(&db.pool, GUILD, MEMBER, HideSource::Discord, hidden)
            .await
            .unwrap();
        runtime
            .handle_interaction_at(&rank, HandlerId::Rank, at)
            .await
            .unwrap();
        runtime
            .handle_interaction_at(&board, HandlerId::Leaderboard, at)
            .await
            .unwrap();
    }
    let edits: Vec<Value> = mock
        .requests()
        .iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(edits.len(), 6);
    assert!(edits[0]["content"]
        .as_str()
        .unwrap()
        .ends_with("\nRooms Sparked: 3 · 2d streak · Founding Regular"));
    assert_eq!(
        edits[1]["content"],
        format!("**Rooms Sparked Leaderboard (2026-Q4)**\n**1.** <@{MEMBER}> · **2**")
    );
    assert_eq!(edits[1]["allowed_mentions"]["parse"], json!([]));
    // Hidden from everyone else, the member still privately reads their own rank.
    assert_eq!(edits[2]["content"], edits[0]["content"]);
    assert_eq!(
        edits[3]["content"],
        "**Rooms Sparked Leaderboard (2026-Q4)**\nNo Rooms Sparked have been earned yet."
    );
    assert_eq!(edits[4..6], edits[..2]);
    let at = two_bot_core::parse_iso_millis("2026-12-01T00:00:00.000Z").unwrap();
    let member = MEMBER.to_string();
    let (_, _, _, progress) = store::visible_rank(
        &db.pool,
        &GUILD.to_string(),
        &member,
        &member,
        at,
        Some(two_bot_testsupport::KNOWN_LIST),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(progress.streak_days, 0);
    db.close().await;
}

/// Starts a local HTTP server for `/leaderboards/discord-sync` that invokes
/// `on_request(call_index)` before returning the JSON `{"list": ...}` body.
async fn dynamic_sync_website<F, Fut>(on_request: F) -> String
where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<String>> + Send + 'static,
{
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(on_request);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let idx = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let list = handler(idx).await;
                let body = json!({ "list": list }).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn overlapping_and_repeated_hide_switches_never_leak_across_boards_or_rank() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use twilight_model::application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        InteractionData,
    };
    use two_bot_core::voice_seeding_store::{set_leaderboard_opt_out, HideSource};

    let db = TestDb::new().await;
    let at_iso = "2026-12-20T00:00:00.000Z";
    let synced_list = two_bot_testsupport::KNOWN_LIST.to_owned();
    let other_member = MEMBER + 1;
    let guild_s = GUILD.to_string();

    for statement in [
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
         VALUES ($1, $2, 900, 900, 0, 0, now()), ($1, $3, 400, 400, 0, 0, now())",
        "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
         VALUES ($1, '2026-Q4', $2, 900, now()), ($1, '2026-Q4', $3, 400, now())",
        "INSERT INTO voice_seeding_daily
           (guild_id, member_id, utc_day, season_id, eligible_solo_seconds, qualified_starter_day, sparks_started)
         VALUES ($1, $2, '2026-12-01', '2026-Q4', 900, true, 2),
                ($1, $3, '2026-12-01', '2026-Q4', 900, true, 1)",
    ] {
        sqlx::query(statement)
            .bind(&guild_s)
            .bind(MEMBER.to_string())
            .bind(other_member.to_string())
            .execute(&db.pool)
            .await
            .unwrap();
    }
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind(&guild_s)
        .execute(&db.pool)
        .await
        .unwrap();

    let ack_ok = || {
        [
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({"id": "99"})),
        ]
    };
    let make_sparks_cmd = || {
        let mut cmd = interaction("leaderboard", false);
        let Some(InteractionData::ApplicationCommand(options)) = &mut cmd.data else {
            unreachable!();
        };
        options.options.push(CommandDataOption {
            name: "board".to_owned(),
            value: CommandOptionValue::String("sparks".to_owned()),
        });
        cmd
    };
    let make_rank_cmd = |viewer_id: u64, target_id: u64| {
        let mut cmd = interaction("rank", false);
        cmd.data = Some(InteractionData::ApplicationCommand(Box::new(
            serde_json::from_value(json!({
                "id": "1",
                "name": "rank",
                "type": 1,
                "options": [{"name": "member", "type": 6, "value": target_id.to_string()}],
                "resolved": {"users": {target_id.to_string(): user(target_id)}}
            }))
            .unwrap(),
        )));
        if let Some(m) = cmd.member.as_mut() {
            m.user = Some(serde_json::from_value(user(viewer_id)).unwrap());
        }
        cmd
    };
    let last_edit = |mock: &MockRest| -> String {
        mock.requests()
            .iter()
            .rev()
            .find(|r| r.method == "PATCH")
            .map(|r| {
                serde_json::from_slice::<Value>(&r.body).unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .unwrap()
    };

    // 1. Reviewer FAIL schedule: Discord hide active during snapshot, then Web hide
    // saves with delayed sync and Discord hide clears BEFORE website confirms.
    // Every public surface (XP board, Sparks board, /rank B->A) MUST withhold instead
    // of leaking A or A's 900 XP.
    for (label, handler, cmd) in [
        (
            "xp",
            HandlerId::Leaderboard,
            interaction("leaderboard", false),
        ),
        ("sparks", HandlerId::Leaderboard, make_sparks_cmd()),
        (
            "rank_other",
            HandlerId::Rank,
            make_rank_cmd(other_member, MEMBER),
        ),
    ] {
        sqlx::query("DELETE FROM leaderboard_hides")
            .execute(&db.pool)
            .await
            .unwrap();
        set_leaderboard_opt_out(&db.pool, GUILD, MEMBER, HideSource::Discord, true)
            .await
            .unwrap();
        let pool_hook = db.pool.clone();
        let list_hook = synced_list.clone();
        let origin = dynamic_sync_website(move |idx| {
            let pool = pool_hook.clone();
            let list = list_hook.clone();
            async move {
                if idx == 0 {
                    // Simulate delayed web sync: clear Discord hide while returning old list.
                    let _ =
                        set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Discord, false)
                            .await;
                    return Some(list);
                }
                // Website now knows the new Web hide has not synced yet.
                None
            }
        })
        .await;
        let mock = MockRest::start(ack_ok().into(), ScriptedResponse::status(500)).await;
        let rt = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)
            .with_website(WebsiteHides::new(&origin));
        let res = rt.handle_interaction_at(&cmd, handler, at_iso).await;
        assert!(
            res.is_err(),
            "{label} must fail closed during delayed web sync"
        );
        let reply = last_edit(&mock);
        assert_eq!(reply, "Ranks are currently unavailable.", "{label}");
        assert!(!reply.contains(&MEMBER.to_string()), "{label}");
        assert!(!reply.contains("900"), "{label}");
    }

    // 2. Reverse switch (Web -> Discord): pause with Web hide active, save Discord
    // hide and clear Web hide (synced list unchanged during retry). First attempt
    // retries, second attempt succeeds with A hidden and positive control B visible.
    sqlx::query("DELETE FROM leaderboard_hides")
        .execute(&db.pool)
        .await
        .unwrap();
    set_leaderboard_opt_out(&db.pool, GUILD, MEMBER, HideSource::Web, true)
        .await
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_hook = Arc::clone(&hits);
    let pool_hook = db.pool.clone();
    let list_hook = synced_list.clone();
    let origin = dynamic_sync_website(move |idx| {
        let pool = pool_hook.clone();
        let list = list_hook.clone();
        hits_hook.fetch_add(1, Ordering::SeqCst);
        async move {
            if idx == 0 {
                let _ =
                    set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Discord, true).await;
                let _ = set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Web, false).await;
            }
            Some(list)
        }
    })
    .await;
    let mock = MockRest::start(
        (0..4).flat_map(|_| ack_ok()).collect(),
        ScriptedResponse::status(500),
    )
    .await;
    let rt = runtime(db.pool.clone(), &mock, OnboardingMode::Legacy)
        .with_website(WebsiteHides::new(&origin));
    rt.handle_interaction_at(
        &interaction("leaderboard", false),
        HandlerId::Leaderboard,
        at_iso,
    )
    .await
    .unwrap();
    let xp_reply = last_edit(&mock);
    assert!(
        hits.load(Ordering::SeqCst) >= 2,
        "must retry on revision change"
    );
    assert!(!xp_reply.contains(&MEMBER.to_string()));
    assert!(xp_reply.contains(&other_member.to_string()));

    // Positive control: Sparks board, /rank B->A (private), /rank A->A (self), /rank B->B.
    rt.handle_interaction_at(&make_sparks_cmd(), HandlerId::Leaderboard, at_iso)
        .await
        .unwrap();
    let sparks_reply = last_edit(&mock);
    assert!(!sparks_reply.contains(&MEMBER.to_string()));
    assert!(sparks_reply.contains(&other_member.to_string()));

    rt.handle_interaction_at(
        &make_rank_cmd(other_member, MEMBER),
        HandlerId::Rank,
        at_iso,
    )
    .await
    .unwrap();
    assert_eq!(last_edit(&mock), "This member's rank is private.");

    rt.handle_interaction_at(&make_rank_cmd(MEMBER, MEMBER), HandlerId::Rank, at_iso)
        .await
        .unwrap();
    assert!(last_edit(&mock).contains("XP **900**"));

    // 3. Repeated switches (Discord -> Web -> Discord) within the retry budget.
    let mut mock2 = MockRest::start(ack_ok().into(), ScriptedResponse::status(500)).await;
    let pool_hook = db.pool.clone();
    let list_hook = synced_list.clone();
    let origin = dynamic_sync_website(move |idx| {
        let pool = pool_hook.clone();
        let list = list_hook.clone();
        async move {
            if idx == 0 {
                let _ = set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Web, true).await;
                let _ =
                    set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Discord, false).await;
            } else if idx == 1 {
                let _ =
                    set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Discord, true).await;
                let _ = set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Web, false).await;
            }
            Some(list)
        }
    })
    .await;
    let rt2 = runtime(db.pool.clone(), &mock2, OnboardingMode::Legacy)
        .with_website(WebsiteHides::new(&origin));
    rt2.handle_interaction_at(
        &interaction("leaderboard", false),
        HandlerId::Leaderboard,
        at_iso,
    )
    .await
    .unwrap();
    let repeated_reply = last_edit(&mock2);
    assert!(!repeated_reply.contains(&MEMBER.to_string()));
    assert!(repeated_reply.contains(&other_member.to_string()));

    // 4. Continuous thrashing (>3 switches) fails closed even on private self-rank.
    let pool_hook = db.pool.clone();
    let list_hook = synced_list.clone();
    let thrash_state = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let origin = dynamic_sync_website(move |_idx| {
        let pool = pool_hook.clone();
        let list = list_hook.clone();
        let state = Arc::clone(&thrash_state);
        async move {
            let next = !state.load(Ordering::SeqCst);
            state.store(next, Ordering::SeqCst);
            let _ = set_leaderboard_opt_out(&pool, GUILD, MEMBER, HideSource::Discord, next).await;
            Some(list)
        }
    })
    .await;
    mock2 = MockRest::start(
        (0..2).flat_map(|_| ack_ok()).collect(),
        ScriptedResponse::status(500),
    )
    .await;
    let rt3 = runtime(db.pool.clone(), &mock2, OnboardingMode::Legacy)
        .with_website(WebsiteHides::new(&origin));
    for (handler, cmd) in [
        (HandlerId::Leaderboard, interaction("leaderboard", false)),
        (HandlerId::Rank, make_rank_cmd(MEMBER, MEMBER)),
    ] {
        let err = rt3.handle_interaction_at(&cmd, handler, at_iso).await;
        assert!(err.is_err());
        assert_eq!(last_edit(&mock2), "Ranks are currently unavailable.");
    }

    db.close().await;
}
