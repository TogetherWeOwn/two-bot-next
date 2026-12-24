//! Discord can deliver an event again under a new sequence. The event log must then hold what one delivery
//! leaves, and still count the same thing really happening again.

use std::collections::BTreeMap;

use two_bot_testsupport::TestDatabase;

use super::*;
use crate::gateway::{DispatchCapture, ShardState};

const MEMBER: &str = "300000000000000001";
/// Stands for an event that Discord sent and the bot never got.
const MISSED: (&str, Value) = ("MISSED", Value::Null);

/// Everything happens, is undone and happens again, so each first and third payload is identical.
fn history() -> Vec<(&'static str, Value)> {
    let user = json!({"id":MEMBER,"username":"mock-member","discriminator":"0"});
    let member = json!({"user":user,"roles":[],"deaf":false,"mute":false,"flags":0,"pending":false,
        "joined_at":"2026-01-01T00:00:00.000000+00:00"});
    let role = |name: &str| {
        json!({"guild_id":GUILD,"role":{"id":"41","name":name,"color":0,
            "colors":{"primary_color":0,"secondary_color":null,"tertiary_color":null},"hoist":false,
            "managed":false,"mentionable":false,"permissions":"0","position":1,"flags":0}})
    };
    let ban = json!({"guild_id":GUILD,"user":user});
    let rsvp = json!({"guild_id":GUILD,"guild_scheduled_event_id":"42","user_id":MEMBER});
    let reaction = json!({"guild_id":GUILD,"channel_id":"43","message_id":"44","user_id":MEMBER,
        "emoji":{"id":null,"name":"x"},"burst":false,"burst_colors":[],"type":0});
    let vote = json!({"guild_id":GUILD,"channel_id":"43","message_id":"44","user_id":MEMBER,"answer_id":1});
    let voice = |channel: Option<&str>| {
        json!({"guild_id":GUILD,"channel_id":channel,"user_id":MEMBER,"member":member,"session_id":"voice",
            "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,
            "self_stream":false,"suppress":false,"request_to_speak_timestamp":null})
    };
    let edit = |at: &str| {
        json!({"guild_id":GUILD,"channel_id":"43","id":"47","author":user,"content":"x",
            "edited_timestamp":at,"embeds":[]})
    };
    vec![
        ("MESSAGE_UPDATE", edit("2026-01-01T00:00:00.000001+00:00")),
        ("MESSAGE_UPDATE", edit("2026-01-01T00:00:00.000002+00:00")),
        ("GUILD_ROLE_UPDATE", role("a")),
        ("GUILD_ROLE_UPDATE", role("b")),
        ("GUILD_ROLE_UPDATE", role("a")),
        ("GUILD_BAN_ADD", ban.clone()),
        ("GUILD_BAN_REMOVE", ban.clone()),
        ("GUILD_BAN_ADD", ban),
        ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp.clone()),
        ("GUILD_SCHEDULED_EVENT_USER_REMOVE", rsvp.clone()),
        ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp),
        ("MESSAGE_REACTION_ADD", reaction.clone()),
        ("MESSAGE_REACTION_REMOVE", reaction.clone()),
        ("MESSAGE_REACTION_ADD", reaction),
        ("MESSAGE_POLL_VOTE_ADD", vote.clone()),
        ("MESSAGE_POLL_VOTE_REMOVE", vote.clone()),
        ("MESSAGE_POLL_VOTE_ADD", vote),
        ("VOICE_STATE_UPDATE", voice(Some("45"))),
        ("VOICE_STATE_UPDATE", voice(None)),
        ("VOICE_STATE_UPDATE", voice(Some("45"))),
    ]
}

/// The same reaction on a message whose reactions are cleared each time.
fn reactions_with_clears() -> Vec<(&'static str, Value)> {
    let reaction = json!({"guild_id":GUILD,"channel_id":"43","message_id":"46","user_id":MEMBER,
        "emoji":{"id":null,"name":"x"},"burst":false,"burst_colors":[],"type":0});
    let clear = json!({"guild_id":GUILD,"channel_id":"43","message_id":"46"});
    vec![
        ("MESSAGE_REACTION_ADD", reaction.clone()),
        ("MESSAGE_REACTION_REMOVE_ALL", clear.clone()),
        ("MESSAGE_REACTION_ADD", reaction),
        ("MESSAGE_REACTION_REMOVE_ALL", clear),
    ]
}

struct Connection {
    mock: MockGateway,
    runner: JoinHandle<Result<(), sqlx::Error>>,
    store: GatewaySessionStore,
    last: u64,
    drained: tokio::sync::watch::Sender<bool>,
    writers: [JoinHandle<()>; 2],
}

impl Connection {
    /// The real shard runner with every collector on. The mock sends READY and a leave, then `dispatches`.
    async fn open(pool: &PgPool, dispatches: Vec<(&'static str, Value)>) -> Self {
        ensure_crypto_provider();
        let guild: u64 = GUILD.parse().unwrap();
        let last = dispatches.len() as u64 + 2;
        let packets = (3..)
            .zip(dispatches)
            .filter(|(_, (kind, _))| *kind != MISSED.0)
            .map(|(seq, (kind, data))| json!({"op":0,"s":seq,"t":kind,"d":data}))
            .collect();
        let mut mock =
            MockGateway::scripted_with_dispatches(false, false, None, false, packets).await;
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0).with_resume_policy(
            two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
        );
        let (drained, closed) = tokio::sync::watch::channel(false);
        let (capture, presence_writer) =
            two_bot::event_capture::Capture::start(guild, pool.clone(), closed);
        let (activity, activity_writer) =
            two_bot::channel_activity::Capture::start(pool.clone(), guild, Some("1")).unwrap();
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        state.capture = Some(capture);
        state.channel_activity = Some(activity);
        state.capture_guild = GUILD.parse().ok();
        state.lifecycle_guild = GUILD.parse().ok();
        state.guild_dispatch_capture = DispatchCapture::all(guild);
        let runner = tokio::spawn(run_shard(
            transport::test_shard(None, &mock.url, None).unwrap(),
            Arc::new(build_pipeline(store.milestones().await.unwrap(), None)),
            state,
            store.clone(),
            None,
            None,
            None,
            None,
            None,
            std::future::pending(),
        ));
        assert_eq!(mock.authentication().await["op"], 2);
        Self {
            mock,
            runner,
            store,
            last,
            drained,
            writers: [presence_writer, activity_writer],
        }
    }

    /// Stops once everything sent is stored. Both batch writers flush what they hold as they close.
    async fn finish(self) {
        self.runner.abort();
        let _ = self.runner.await;
        self.drained.send(true).unwrap();
        for writer in self.writers {
            writer.await.unwrap();
        }
        self.mock.task.abort();
    }
}

async fn counts(pool: &PgPool) -> BTreeMap<String, i64> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT event_type, count(*) FROM event_store
         WHERE user_id IS DISTINCT FROM '77' GROUP BY event_type",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

fn each_once(events: &[(&'static str, Value)]) -> BTreeMap<String, i64> {
    let mut expected = BTreeMap::new();
    for (kind, _) in events {
        *expected.entry((*kind).to_owned()).or_default() += 1;
    }
    expected
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci".into());
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database")
}

/// What is stored after the events arrive in this order over one connection.
async fn stored_after(events: Vec<(&'static str, Value)>) -> BTreeMap<String, i64> {
    let db = database().await;
    let connection = Connection::open(db.pool(), events).await;
    wait_sequence(&connection.store, connection.last).await;
    connection.finish().await;
    let stored = counts(db.pool()).await;
    db.close().await.unwrap();
    stored
}

#[tokio::test]
async fn redelivery_under_a_new_sequence_leaves_what_one_delivery_leaves() {
    let twice = history()
        .into_iter()
        .flat_map(|event| [event.clone(), event])
        .collect();
    assert_eq!(stored_after(twice).await, each_once(&history()));
}

#[tokio::test]
async fn real_repeats_in_one_burst_all_count() {
    let events = [history(), reactions_with_clears()].concat();
    assert_eq!(stored_after(events.clone()).await, each_once(&events));
}

/// The bot may have missed that the member came back.
#[tokio::test]
async fn a_leave_repeats_the_one_before_only_if_nothing_was_missed() {
    let user = json!({"id":MEMBER,"username":"mock-member","discriminator":"0"});
    let left = ("GUILD_MEMBER_REMOVE", json!({"guild_id":GUILD,"user":user}));
    for (events, leaves) in [
        (vec![left.clone(), left.clone()], 1),
        (vec![left.clone(), MISSED, left], 2),
    ] {
        let expected = BTreeMap::from([("GUILD_MEMBER_REMOVE".to_owned(), leaves)]);
        assert_eq!(stored_after(events).await, expected);
    }
}
