//! The bot stops after it saved a level-up and before the member got the role.
//! Discord then sends the message again, and that pass must give the role
//! (#3498). The store, the pipeline and the send lane are the real ones. Only
//! Discord is a loopback double.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::json;
use sqlx::PgPool;
use tokio::time::Instant;
use twilight_model::gateway::event::Event;
use two_bot_core::{
    leveling::{LevelRoleReward, XpAward, XpSource},
    leveling_store as store,
    send_admission::{PgSendAdmission, SendAdmission},
    MemStore, OnboardingGates, OnboardingMode,
};
use two_bot_discord::{
    leveling_runtime::LevelingRuntimeError, pipeline::MessageEligibility, ActionExecutor,
    LevelingRuntime, OrderedLevelingPipeline,
};
use two_bot_testsupport::TestDatabase;

use crate::common::{MockRest, RestRequest, ScriptedResponse};

const GUILD: u64 = 1545644954272137297;
const MEMBER: u64 = 100000000000000001;
const CHANNEL: u64 = 300000000000000001;
const ROLE: &str = "400000000000000001";
const TOKEN: &str = "made-up-level-role-replay";
/// `CHECKPOINT_IO_MAX` in the gateway. A slower dispatch fails, and the bot stops.
const DISPATCH_MAX: Duration = Duration::from_secs(5);

fn at(seconds: i64) -> String {
    two_bot_core::format_iso_millis(1_786_771_200_000 + seconds * 1000)
}

/// A message this many seconds into the test. The same second is the same message.
fn message(member: u64, seconds: i64) -> Event {
    let body = json!({
        "id": (4_000_000_000_000_000_000_u64 + seconds as u64).to_string(),
        "guild_id": GUILD.to_string(), "channel_id": CHANNEL.to_string(),
        "author": {"id": member.to_string(), "username": "member", "discriminator": "0", "bot": false},
        "content": "hello there", "timestamp": at(seconds).replace('Z', "+00:00"),
        "edited_timestamp": null, "tts": false, "mention_everyone": false, "mentions": [],
        "mention_roles": [], "attachments": [], "embeds": [], "pinned": false, "type": 0,
        "components": []
    });
    Event::MessageCreate(Box::new(serde_json::from_value(body).unwrap()))
}

/// A member of a real database, with a role for level 1.
struct World {
    db: TestDatabase,
    pool: PgPool,
}

impl World {
    async fn new(xp: i64) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("disposable migrated fixture");
        let pool = db.pool().clone();
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, imported_xp, updated_at)
             VALUES ($1, $2, $3, $3, now())",
        )
        .bind(GUILD.to_string())
        .bind(MEMBER.to_string())
        .bind(xp)
        .execute(&pool)
        .await
        .unwrap();
        let reward = LevelRoleReward {
            level: 1,
            role_id: ROLE.into(),
        };
        store::replace_role_rewards(&pool, &GUILD.to_string(), &[reward])
            .await
            .unwrap();
        Self { db, pool }
    }

    /// What a bot leaves that stopped right after it saved this message's XP.
    async fn saved_without_role(&self, seconds: i64) -> XpAward {
        let (guild, member, channel) = (GUILD.to_string(), MEMBER.to_string(), CHANNEL.to_string());
        let length = Some("hello there".len());
        store::award_message(
            &self.pool,
            &guild,
            &member,
            &at(seconds),
            Some(&channel),
            length,
            false,
        )
        .await
        .unwrap()
    }

    /// A bot that has just started gets this message.
    async fn receive(
        &self,
        discord: &MockRest,
        seconds: i64,
    ) -> Result<Vec<XpAward>, LevelingRuntimeError> {
        self.receive_for(discord, MEMBER, seconds).await
    }

    async fn receive_for(
        &self,
        discord: &MockRest,
        member: u64,
        seconds: i64,
    ) -> Result<Vec<XpAward>, LevelingRuntimeError> {
        let lane = Arc::new(self.lane());
        let rest = ActionExecutor::with_admission(TOKEN.into(), Some(discord.origin()), lane);
        let runtime = LevelingRuntime::new(
            self.pool.clone(),
            Arc::new(rest.unwrap()),
            GUILD,
            OnboardingGates {
                mode: OnboardingMode::Legacy,
                dry_run: false,
            },
        );
        OrderedLevelingPipeline::new(MemStore::new(), Some(runtime))
            .handle_at(
                &message(member, seconds),
                &at(seconds),
                MessageEligibility::default(),
            )
            .await
    }

    fn lane(&self) -> PgSendAdmission {
        PgSendAdmission::new(self.pool.clone(), TOKEN).unwrap()
    }

    /// The member's XP and how many awards made it.
    async fn saved(&self) -> (i64, i64) {
        sqlx::query_as("SELECT (SELECT xp FROM member_levels), (SELECT count(*) FROM xp_awards)")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn close(self) {
        self.db.close().await.unwrap();
    }
}

/// A Discord that remembers the member's roles. `refuse` may answer instead.
async fn discord(
    refuse: impl Fn(&RestRequest) -> Option<ScriptedResponse> + Send + Sync + 'static,
) -> MockRest {
    let held = Mutex::new(BTreeSet::new());
    MockRest::with_responder(move |request| {
        if let Some(refusal) = refuse(request) {
            return refusal;
        }
        let mut held = held.lock().unwrap();
        match (request.method.as_str(), request.path.rsplit_once("/roles/")) {
            ("GET", None) => ScriptedResponse::json(200, json!({ "roles": *held })),
            ("PUT", Some((_, role))) => {
                held.insert(role.to_owned());
                ScriptedResponse::status(204)
            }
            _ => ScriptedResponse::status(500),
        }
    })
    .await
}

/// The roles Discord was asked to give, in order.
fn given(discord: &MockRest) -> Vec<String> {
    let requests = discord.requests();
    let writes = requests.iter().filter(|request| request.method == "PUT");
    writes
        .map(|write| write.path.rsplit('/').next().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_message_that_comes_back_gives_the_role_of_its_level_up() {
    let world = World::new(90).await;
    assert!(world.saved_without_role(0).await.leveled_up);
    let discord = discord(|_| None).await;

    let awards = world.receive(&discord, 0).await.unwrap();

    assert_eq!(given(&discord), [ROLE], "the role of level 1, once");
    assert_eq!(world.saved().await, (105, 1), "the XP is not added again");
    assert_eq!(
        awards,
        [XpAward {
            awarded: 0,
            total_xp: 105,
            level: 1,
            previous_level: 0,
            leveled_up: true,
        }]
    );

    world.receive(&discord, 0).await.unwrap();
    assert_eq!(given(&discord), [ROLE], "the member already has it");
    discord.shutdown().await;
    world.close().await;
}

/// The gateway saves one checkpoint for several messages, so later ones can be
/// saved too when the bot stops.
#[tokio::test]
async fn the_role_is_given_when_later_messages_were_saved_too() {
    let world = World::new(90).await;
    for seconds in [0, 60, 120] {
        world.saved_without_role(seconds).await;
    }
    let discord = discord(|_| None).await;
    for seconds in [0, 60, 120] {
        world.receive(&discord, seconds).await.unwrap();
    }
    assert_eq!(given(&discord), [ROLE]);
    assert_eq!(discord.requests().len(), 2, "only the first one leveled up");
    // The third message in one channel within ten minutes earns half.
    assert_eq!(world.saved().await, (127, 3));
    discord.shutdown().await;
    world.close().await;
}

#[tokio::test]
async fn replay_does_not_credit_a_later_message_or_voice_level() {
    for source in [XpSource::Message, XpSource::Voice] {
        let world = World::new(80).await;
        let first = world.saved_without_role(0).await;
        assert!(!first.leveled_up);
        let later = match source {
            XpSource::Message => world.saved_without_role(60).await,
            XpSource::Voice => store::award_voice(
                &world.pool,
                &GUILD.to_string(),
                &MEMBER.to_string(),
                60,
                &at(2),
                None,
            )
            .await
            .unwrap(),
        };
        assert!(later.leveled_up);
        let discord = discord(|_| None).await;
        let replay = world.receive(&discord, 0).await.unwrap()[0];
        assert!(!replay.leveled_up);
        assert_eq!((replay.previous_level, replay.level), (0, 0));
        assert_eq!((replay.awarded, replay.total_xp), (0, later.total_xp));
        assert!(discord.requests().is_empty());
        discord.shutdown().await;
        world.close().await;
    }
}

/// A failed role call stops the bot before its checkpoint, so the message
/// comes back after that as well.
#[tokio::test]
async fn a_role_that_failed_the_first_time_is_given_when_the_message_comes_back() {
    let world = World::new(90).await;
    let failures = Mutex::new(1);
    let discord = discord(move |request| {
        let mut left = failures.lock().unwrap();
        let fail = request.method == "PUT" && *left > 0;
        fail.then(|| {
            *left -= 1;
            ScriptedResponse::rate_limited(0.05, "0.05")
        })
    })
    .await;
    let error = world.receive(&discord, 0).await.unwrap_err();
    assert_eq!(error.committed_awards().len(), 1, "{error}");
    tokio::time::sleep(Duration::from_millis(100)).await;

    world.receive(&discord, 0).await.unwrap();
    assert_eq!(given(&discord), [ROLE, ROLE], "refused once, then given");
    assert_eq!(world.saved().await, (105, 1));
    discord.shutdown().await;
    world.close().await;
}

/// An error stops the bot and brings the same message back. A role that
/// Discord never accepts must not do that again and again.
#[tokio::test]
async fn a_role_that_discord_does_not_accept_does_not_stop_the_bot_again() {
    let slow = ScriptedResponse::status(204).delayed(Duration::from_secs(30));
    for (case, method, answer) in [
        ("the member left", "GET", ScriptedResponse::status(404)),
        ("no permission", "PUT", ScriptedResponse::status(403)),
        ("server error", "PUT", ScriptedResponse::status(500)),
        ("no answer", "PUT", slow),
    ] {
        let world = World::new(90).await;
        world.saved_without_role(0).await;
        let discord =
            discord(move |request| (request.method == method).then(|| answer.clone())).await;
        let started = Instant::now();
        let replayed = world.receive(&discord, 0).await;
        assert!(replayed.is_ok(), "{case}: {replayed:?}");
        assert!(started.elapsed() < DISPATCH_MAX, "{case}: too slow");
        let asked = discord.requests();
        let asked = asked.iter().filter(|request| request.method == method);
        assert_eq!(asked.count(), 1, "{case}: asked once");
        discord.shutdown().await;
        world.close().await;
    }
}

#[tokio::test]
async fn replay_put_failure_allows_the_next_members_level_role() {
    for failure in [
        ScriptedResponse::status(500),
        ScriptedResponse::status(204).delayed(Duration::from_millis(4500)),
    ] {
        let world = World::new(90).await;
        world.saved_without_role(0).await;
        let next = MEMBER + 1;
        store::award(
            &world.pool,
            &GUILD.to_string(),
            &next.to_string(),
            XpSource::Voice,
            90,
            &at(-600),
            None,
        )
        .await
        .unwrap();
        let discord = discord(move |r| {
            (r.method == "PUT" && r.path.contains(&format!("/members/{MEMBER}/")))
                .then(|| failure.clone())
        })
        .await;

        world.receive(&discord, 0).await.unwrap();
        let awards = world.receive_for(&discord, next, 1).await.unwrap();
        assert_eq!(awards[0].total_xp, 105);
        assert_eq!(given(&discord), [ROLE, ROLE]);
        let requests = discord.requests();
        assert_eq!(requests.len(), 4);
        assert!(requests[2].path.ends_with(&format!("/members/{next}")));
        assert!(requests[3]
            .path
            .ends_with(&format!("/members/{next}/roles/{ROLE}")));
        discord.shutdown().await;
        world.close().await;
    }
}

/// Many jobs call Discord right after a start, and the send lane takes one call
/// at a time. A refused call was never sent.
#[tokio::test]
async fn a_message_that_comes_back_waits_for_another_call_in_the_send_lane() {
    let world = World::new(90).await;
    world.saved_without_role(0).await;
    let discord = discord(|_| None).await;

    let other_call = world.lane().admit().await.unwrap();
    let (replayed, released) = tokio::join!(world.receive(&discord, 0), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        other_call
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .map(drop)
    });
    released.unwrap();
    replayed.unwrap();
    assert_eq!(given(&discord), [ROLE]);
    discord.shutdown().await;
    world.close().await;
}

#[tokio::test]
async fn a_send_lane_that_stays_busy_keeps_the_message_for_the_next_start() {
    let world = World::new(90).await;
    world.saved_without_role(0).await;
    let discord = discord(|_| None).await;

    let other_call = world.lane().admit().await.unwrap();
    let started = Instant::now();
    let replayed = world.receive(&discord, 0).await;
    assert!(
        replayed.is_err(),
        "the checkpoint must not pass a lost role"
    );
    assert!(started.elapsed() < DISPATCH_MAX);
    assert!(discord.requests().is_empty());

    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    world.receive(&discord, 0).await.unwrap();
    assert_eq!(given(&discord), [ROLE]);
    assert_eq!(world.saved().await, (105, 1));
    discord.shutdown().await;
    world.close().await;
}

#[tokio::test]
async fn messages_that_reached_no_level_ask_discord_nothing() {
    let discord = discord(|_| None).await;

    let world = World::new(10).await;
    world.saved_without_role(0).await;
    for seconds in [0, 1, 59] {
        world.receive(&discord, seconds).await.unwrap();
    }
    assert_eq!(world.saved().await, (25, 1));
    world.close().await;

    // Level 1 came from the first message. The others are new and too early.
    let world = World::new(90).await;
    world.saved_without_role(0).await;
    for seconds in [1, 59] {
        world.receive(&discord, seconds).await.unwrap();
    }
    assert_eq!(world.saved().await, (105, 1));
    world.close().await;

    assert!(discord.requests().is_empty());
    discord.shutdown().await;
}
