//! Discord can deliver an event again under a new sequence. The event log must then hold what one delivery
//! leaves, and still count the same thing really happening again.

use std::collections::BTreeMap;

use two_bot_testsupport::TestDatabase;

use super::*;
use crate::gateway::{DispatchCapture, ShardState};

/// Of full length, because the retention of a server that goes away checks its ID.
const GUILD: &str = "200000000000002222";
const MEMBER: &str = "300000000000000001";
/// Stands for a message that Discord sent and the bot never got.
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
        Self::open_with_lifecycle(pool, dispatches, true).await
    }

    async fn open_with_lifecycle(
        pool: &PgPool,
        dispatches: Vec<(&'static str, Value)>,
        lifecycle: bool,
    ) -> Self {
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
        let store = store(pool).with_resume_policy(
            two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
        );
        let (drained, closed) = tokio::sync::watch::channel(false);
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        let gaps = || state.fact_capture.gaps();
        let (capture, presence_writer) =
            two_bot::event_capture::Capture::start(guild, pool.clone(), closed, gaps());
        capture.follow(store.clone());
        let (activity, activity_writer) =
            two_bot::channel_activity::Capture::start(store.clone(), guild, Some("1"), gaps())
                .unwrap();
        state.capture = Some(capture);
        state.channel_activity = Some(activity);
        state.capture_guild = GUILD.parse().ok();
        state.lifecycle_guild = lifecycle.then(|| GUILD.parse().unwrap());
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
    stored_after_with_lifecycle(events, true).await
}

async fn stored_after_with_lifecycle(
    events: Vec<(&'static str, Value)>,
    lifecycle: bool,
) -> BTreeMap<String, i64> {
    let db = database().await;
    let connection = Connection::open_with_lifecycle(db.pool(), events, lifecycle).await;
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

#[tokio::test]
async fn a_ban_after_a_permission_change_counts_without_a_sequence_gap() {
    let events = history();
    let mut role = events[2].clone();
    let ban = events[5].clone();
    let mut real = vec![ban.clone(), role.clone()];
    role.1["role"]["permissions"] = json!("8");
    real.extend([role, ban.clone(), events[6].clone(), ban]);
    let twice = real.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
    assert_eq!(stored_after(twice).await, each_once(&real));
}

async fn assert_reopening_keeps_thread_member_updates(lifecycle: bool) {
    let joined = "2026-01-01T00:00:00.000000+00:00";
    let thread = |archived: bool| {
        (
            "THREAD_UPDATE",
            json!({"guild_id":GUILD,"id":"48","type":11,"owner_id":MEMBER,
            "parent_id":"43","name":"thread","thread_metadata":{"archived":archived,
            "auto_archive_duration":1440,"locked":false,"archive_timestamp":joined}}),
        )
    };
    let member = |flags: u64| {
        (
            "THREAD_MEMBER_UPDATE",
            json!({"guild_id":GUILD,"id":"48","user_id":MEMBER,
            "join_timestamp":joined,"flags":flags}),
        )
    };
    let real = vec![
        thread(true),
        thread(false),
        member(1),
        thread(true),
        thread(false),
        member(1),
        member(2),
        member(1),
    ];
    let twice = real.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
    assert_eq!(
        stored_after_with_lifecycle(twice, lifecycle).await,
        each_once(&real)
    );
}

#[tokio::test]
async fn reopening_and_flag_changes_keep_the_original_thread_join_time() {
    assert_reopening_keeps_thread_member_updates(true).await;
}

#[tokio::test]
async fn reopening_keeps_thread_member_update_without_lifecycle_capture() {
    assert_reopening_keeps_thread_member_updates(false).await;
}

#[tokio::test]
async fn changes_in_unmodeled_member_fields_survive_immediate_copies() {
    let real: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|value| {
            (
                "GUILD_MEMBER_UPDATE",
                json!({"guild_id":GUILD,"user":{"id":MEMBER,"username":"mock-member",
            "discriminator":"0"},"roles":[],"joined_at":"2026-01-01T00:00:00.000000+00:00",
            "banner":value.repeat(32),"flags":0,"pending":false}),
            )
        })
        .collect();
    let twice = real.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
    assert_eq!(stored_after(twice).await, each_once(&real));
}

#[tokio::test]
async fn a_channel_or_role_change_can_hide_a_reaction_or_vote_removal() {
    let events = history();
    let reaction = events[11].clone();
    let vote = events[14].clone();
    let channel = |deny: &str| {
        (
            "CHANNEL_UPDATE",
            json!({"guild_id":GUILD, "id":"43", "type":0,
        "name":"general", "permission_overwrites":[{"id":"41","type":0,"allow":"0","deny":deny}]}),
        )
    };
    let mut role = events[2].clone();
    role.1["role"]["permissions"] = json!("8");
    let real = vec![
        reaction.clone(),
        vote.clone(),
        channel("1024"),
        channel("0"),
        reaction.clone(),
        vote.clone(),
        events[2].clone(),
        role,
        reaction,
        vote,
    ];
    let twice = real.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
    assert_eq!(stored_after(twice).await, each_once(&real));
}

/// The bot may have missed that a member came back, or that a reaction or a ban was taken back. Discord sends
/// nothing during an outage of the server, and then the sequence has no hole.
#[tokio::test]
async fn an_event_repeats_the_one_before_only_if_nothing_was_missed() {
    let user = json!({"id":MEMBER,"username":"mock-member","discriminator":"0"});
    // Past the two edits, `history` has threes of an event, what undoes it, and the event again.
    let mut events: Vec<_> = history()[2..].iter().step_by(3).cloned().collect();
    events.push(("GUILD_MEMBER_REMOVE", json!({"guild_id":GUILD,"user":user})));
    let outage = ("GUILD_DELETE", json!({"id":GUILD,"unavailable":true}));
    for (between, times) in [(vec![], 1), (vec![MISSED], 2), (vec![outage], 2)] {
        let delivered = events
            .iter()
            .flat_map(|event| [vec![event.clone()], between.clone(), vec![event.clone()]].concat())
            .collect();
        let expected = events.iter().map(|(kind, _)| ((*kind).to_owned(), times));
        assert_eq!(stored_after(delivered).await, expected.collect());
    }
}

/// No join is stored for a member that is a bot, so nothing on record says that it came back.
#[tokio::test]
async fn each_real_leave_of_a_bot_counts() {
    ensure_crypto_provider();
    let user = json!({"id":MEMBER,"username":"mock-bot","discriminator":"0","bot":true});
    let left = |seq: u64| json!({"op":0,"s":seq,"t":"GUILD_MEMBER_REMOVE","d":{"guild_id":GUILD,"user":user}});
    let joined = json!({"op":0,"s":3,"t":"GUILD_MEMBER_ADD","d":{
        "guild_id":GUILD,"user":user,"roles":[],"deaf":false,"mute":false,"flags":0,
        "pending":false,"joined_at":"2026-01-01T00:00:00.000000+00:00"}});
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (send, mut frames) = mpsc::channel::<Value>(8);
    let ready_url = url.clone();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
        ws.send(Message::text(
            json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string(),
        ))
        .await
        .unwrap();
        while let Some(Ok(message)) = ws.next().await {
            if message.is_text()
                && serde_json::from_str::<Value>(message.as_text().unwrap()).unwrap()["op"] == 2
            {
                ws.send(Message::text(ready(&ready_url, "bot-leaves").to_string()))
                    .await
                    .unwrap();
                break;
            }
        }
        while let Some(frame) = frames.recv().await {
            ws.send(Message::text(frame.to_string())).await.unwrap();
        }
    });
    let db = database().await;
    let store = store(db.pool()).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
    );
    let state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
    let runner = tokio::spawn(run_shard(
        transport::test_shard(None, &url, None).unwrap(),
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
    // Separate the two leaves by more than a millisecond so `events.idempotency_key` differs.
    send.send(left(2)).await.unwrap();
    send.send(joined).await.unwrap();
    wait_sequence(&store, 3).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    send.send(left(4)).await.unwrap();
    wait_sequence(&store, 4).await;
    runner.abort();
    let _ = runner.await;
    peer.abort();
    let leaves: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE event_type = 'member_leave' AND member_id = $1",
    )
    .bind(MEMBER)
    .fetch_one(db.pool())
    .await
    .unwrap();
    db.close().await.unwrap();
    assert_eq!(leaves, 2);
}

/// Keeps every save that needs this lock waiting until the transaction ends.
async fn hold(pool: &PgPool, lock: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock)
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

async fn wait_until(what: &str, done: impl AsyncFn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waited too long until {what}"));
}

/// One writer saves the reactions and another one the clears. Either can be behind.
#[tokio::test]
async fn a_reaction_after_a_clear_counts_whichever_is_saved_first() {
    let [reaction, (_, on_message), ..] = &reactions_with_clears()[..] else {
        panic!("a reaction and a clear");
    };
    let mut on_emoji = on_message.clone();
    on_emoji["emoji"] = reaction.1["emoji"].clone();
    for (clear, cleared) in [
        ("MESSAGE_REACTION_REMOVE_ALL", on_message.clone()),
        ("MESSAGE_REACTION_REMOVE_EMOJI", on_emoji),
    ] {
        let mut elsewhere = reaction.clone();
        elsewhere.1["message_id"] = json!("48");
        // The last two are copies.
        let events = vec![
            elsewhere.clone(),
            reaction.clone(),
            (clear, cleared.clone()),
            reaction.clone(),
            reaction.clone(),
            elsewhere,
        ];
        let expected = BTreeMap::from([(reaction.0.to_owned(), 3), (clear.to_owned(), 1)]);
        assert_eq!(stored_after(events.clone()).await, expected, "{clear}");

        // Exercise both commit orders without blocking READY or racing the shard's
        // checkpoint deadline. The channel writer observes the same sequence in both.
        for clear_first in [true, false] {
            let db = database().await;
            let gateway = store(db.pool());
            let cursor = GatewaySession {
                session_id: "one".into(),
                sequence: 3,
                resume_url: "wss://gateway.discord.gg".into(),
                updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
            };
            let save_clear = async {
                let text = json!({"d": cleared}).to_string();
                let extra = two_bot_cutover::guild_dispatch_capture::GuildDispatchCapture::project(
                    GUILD.parse().unwrap(),
                    clear,
                    &text,
                )
                .unwrap();
                gateway
                    .commit_dispatch_with_capture(
                        &cursor,
                        Default::default(),
                        None,
                        Some(two_bot_cutover::gateway_session::GatewayCapture {
                            extra: Some(extra),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
            };
            let save_reactions = async {
                let (capture, writer) = start_activity(db.pool());
                for (seq, (kind, data)) in (1..).zip(&events) {
                    capture.observe(
                        two_bot::channel_activity::Kind::from_dispatch(kind),
                        &json!({"d":data}).to_string(),
                        &cursor.session_id,
                        seq,
                        cursor.updated_at_ms,
                    );
                }
                drop(capture);
                writer.await.unwrap();
            };
            if clear_first {
                save_clear.await;
                assert_eq!(
                    counts(db.pool()).await,
                    BTreeMap::from([(clear.to_owned(), 1)])
                );
                save_reactions.await;
            } else {
                save_reactions.await;
                assert_eq!(
                    counts(db.pool()).await,
                    BTreeMap::from([(reaction.0.to_owned(), 3)])
                );
                save_clear.await;
            }
            let stored = counts(db.pool()).await;
            db.close().await.unwrap();
            assert_eq!(stored, expected, "{clear}, clear first: {clear_first}");
        }
    }
}

fn store(pool: &PgPool) -> GatewaySessionStore {
    GatewaySessionStore::new(pool.clone(), GUILD.into(), 0)
}

fn start_activity(pool: &PgPool) -> (two_bot::channel_activity::Capture, JoinHandle<()>) {
    let guild = GUILD.parse().unwrap();
    two_bot::channel_activity::Capture::start(store(pool), guild, Some("1"), Default::default())
        .unwrap()
}

fn react(capture: &two_bot::channel_activity::Capture, kind: &str, sequence: u64) {
    let kind = two_bot::channel_activity::Kind::from_dispatch(kind);
    let text = json!({"d": reactions_with_clears()[0].1}).to_string();
    let now = two_bot_core::funnel::now_millis_for_test();
    capture.observe(kind, &text, "one", sequence, now);
}

/// What the bot could not save is missing from the history too.
#[tokio::test]
async fn a_reaction_after_a_lost_batch_counts() {
    let db = database().await;
    let (capture, writer) = start_activity(db.pool());
    let deliver = |kind, sequence| react(&capture, kind, sequence);
    deliver("MESSAGE_REACTION_ADD", 1);
    wait_until("the reaction is saved", async || {
        !counts(db.pool()).await.is_empty()
    })
    .await;
    let held = hold(db.pool(), &format!("event-identity:{GUILD}")).await;
    deliver("MESSAGE_REACTION_REMOVE", 2);
    wait_until("the removal is lost", async || !capture.health().healthy()).await;
    held.rollback().await.unwrap();
    deliver("MESSAGE_REACTION_ADD", 3);
    deliver("MESSAGE_REACTION_ADD", 4);
    drop(capture);
    writer.await.unwrap();
    let stored = counts(db.pool()).await;
    db.close().await.unwrap();
    assert_eq!(
        stored,
        BTreeMap::from([("MESSAGE_REACTION_ADD".to_owned(), 2)])
    );
}

/// A new process cannot know what the last one failed to save.
#[tokio::test]
async fn a_reaction_after_a_restart_counts() {
    let db = database().await;
    // The third process gets what the second one got, under the same sequences.
    for sequences in [1..2, 2..4, 2..4] {
        let (capture, writer) = start_activity(db.pool());
        for sequence in sequences {
            react(&capture, "MESSAGE_REACTION_ADD", sequence);
        }
        drop(capture);
        writer.await.unwrap();
    }
    let stored = counts(db.pool()).await;
    db.close().await.unwrap();
    assert_eq!(
        stored,
        BTreeMap::from([("MESSAGE_REACTION_ADD".to_owned(), 2)])
    );
}
