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
    pipeline::MessageEligibility, ActionExecutor, LevelingRuntime, OrderedLevelingPipeline,
};
use two_bot_testsupport::TestDatabase;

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
    /// The member chose level roles (they are opt-in).
    async fn opt_in(&self) {
        store::set_level_role_choice(&self.pool, &GUILD.to_string(), &MEMBER.to_string(), true)
            .await
            .unwrap();
    }
    async fn close(self) {
        self.fixture.close().await.expect("drop test database");
    }
}

#[tokio::test]
#[ignore = "requires approved agent-testdb or credential-free CI service"]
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

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires approved agent-testdb or credential-free CI service"]
async fn ordered_gateway_concurrent_sources_award_once_and_read_back_rewards() {
    let db = TestDb::new().await;
    db.seed(90).await;
    db.opt_in().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"roles":[]})),
            ScriptedResponse::status(204),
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
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "PUT");
    assert!(requests[1].path.ends_with(&format!("/roles/{ROLE}")));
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

#[tokio::test]
#[ignore = "requires approved agent-testdb or credential-free CI service"]
async fn eligibility_unknown_duration_reconnect_and_session_mode_are_preserved() {
    let db = TestDb::new().await;
    db.seed(90).await;
    db.opt_in().await;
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
async fn dry_run_and_guild_fence_preserve_xp_without_private_interaction_dispatch() {
    let db = TestDb::new().await;
    db.seed(90).await;
    db.opt_in().await;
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
async fn gateway_reward_and_interaction_executor_errors_propagate() {
    let db = TestDb::new().await;
    db.seed(90).await;
    db.opt_in().await;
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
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
#[ignore = "requires approved agent-testdb or credential-free CI service"]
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
#[ignore = "requires a disposable test database"]
async fn spark_board_and_rank_apply_visibility_before_rendering() {
    use twilight_model::application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        InteractionData,
    };
    let db = TestDb::new().await;
    use two_bot_core::voice_seeding_store::set_leaderboard_opt_out;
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
        set_leaderboard_opt_out(&db.pool, GUILD, MEMBER, hidden)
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
    assert_eq!(edits[2]["content"], "This member's rank is private.");
    assert_eq!(
        edits[3]["content"],
        "**Rooms Sparked Leaderboard (2026-Q4)**\nNo Rooms Sparked have been earned yet."
    );
    assert_eq!(edits[4..6], edits[..2]);
    let at = two_bot_core::parse_iso_millis("2026-12-01T00:00:00.000Z").unwrap();
    let (_, _, _, progress) =
        store::visible_rank(&db.pool, &GUILD.to_string(), &MEMBER.to_string(), at)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(progress.streak_days, 0);
    db.close().await;
}

/// Discord for one member: their roles, and role writes that change them.
async fn role_discord(held: Arc<std::sync::Mutex<Vec<String>>>) -> MockRest {
    MockRest::with_responder(move |request| {
        let path = request
            .path
            .strip_prefix("/api/v10")
            .unwrap_or(&request.path);
        let member_path = format!("/guilds/{GUILD}/members/{MEMBER}");
        let mut held = held.lock().unwrap();
        match (request.method.as_str(), path) {
            ("GET", path) if path == member_path => {
                ScriptedResponse::json(200, json!({"user":user(MEMBER),"roles":*held}))
            }
            (method @ ("PUT" | "DELETE"), path)
                if path.starts_with(&format!("{member_path}/roles/")) =>
            {
                let role = path.rsplit('/').next().unwrap_or_default().to_owned();
                held.retain(|id| *id != role);
                if method == "PUT" {
                    held.push(role);
                }
                ScriptedResponse::status(204)
            }
            _ => ScriptedResponse::status(500),
        }
    })
    .await
}

fn muted_voice(channel: Option<u64>) -> Event {
    let mut event = voice(channel);
    if let Event::VoiceStateUpdate(state) = &mut event {
        state.0.self_mute = true;
    }
    event
}

/// One UTC day's 20 muted voice minutes: 100 voice XP, no message.
async fn quiet_voice_day(pipeline: &OrderedLevelingPipeline<MemStore>, day: i64) -> bool {
    let start = day * 86_400;
    pipeline
        .handle_at(
            &muted_voice(Some(CHANNEL)),
            &at(start),
            MessageEligibility::default(),
        )
        .await
        .unwrap();
    pipeline
        .handle_at(
            &voice(None),
            &at(start + 20 * 60),
            MessageEligibility::default(),
        )
        .await
        .unwrap()
        .first()
        .is_some_and(|award| award.leveled_up)
}

/// Level reward roles are the member's choice. Twenty muted voice minutes
/// reach level 1 in every mode, but only a member who opted in gets the
/// rung; one who never chose or who withdrew gets no role write at all.
#[tokio::test(flavor = "current_thread")]
async fn level_roles_go_only_to_members_who_chose_them() {
    if std::env::var("TWO_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP level role choice: TWO_TEST_DATABASE_URL is not set");
        return;
    }
    for mode in [
        OnboardingMode::Legacy,
        OnboardingMode::Anchor,
        OnboardingMode::Session,
    ] {
        for choice in [None, Some(false), Some(true)] {
            let db = TestDb::new().await;
            db.seed(0).await;
            if let Some(opted_in) = choice {
                store::set_level_role_choice(
                    &db.pool,
                    &GUILD.to_string(),
                    &MEMBER.to_string(),
                    opted_in,
                )
                .await
                .unwrap();
            }
            let held = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let mock = role_discord(Arc::clone(&held)).await;
            let pipeline = OrderedLevelingPipeline::new(
                MemStore::new(),
                Some(runtime(db.pool.clone(), &mock, mode)),
            );
            assert!(
                quiet_voice_day(&pipeline, 0).await,
                "{mode:?} {choice:?}: 20 muted minutes reach level 1"
            );
            let granted = choice == Some(true) && mode != OnboardingMode::Session;
            let expected = if granted {
                vec![ROLE.to_owned()]
            } else {
                vec![]
            };
            let roles = held.lock().unwrap().clone();
            eprintln!(
                "level roles | {mode:?} | choice {choice:?} | muted voice 20 min | roles {roles:?}"
            );
            assert_eq!(roles, expected, "{mode:?} {choice:?}");
            if !granted {
                assert!(
                    mock.requests().is_empty(),
                    "{mode:?} {choice:?}: no Discord request"
                );
            }
            mock.shutdown().await;
            db.close().await;
        }
    }
}
