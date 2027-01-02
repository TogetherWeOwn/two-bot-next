//! Many members use a text command at once (#3600), behind the real send lane.
//! Discord is a loopback mock. Every id is made up.

use super::*;

use std::collections::HashMap;

use twilight_model::gateway::payload::incoming::MessageCreate;
use two_bot_core::custom_commands::PutCommandInput;
use two_bot_core::send_admission::{AdmissionPermit, PgSendAdmission, SendAdmission as _};
use two_bot_testsupport::TestDatabase;

use crate::command_runtime::{CommandDispatchGuard, DISPATCH_LIMITS, LANE_TEXT_COMMANDS};
use crate::gateway_commands::GatewayCommandConfig;

const TOKEN: &str = "text-command-burst-fixture";
const COMMAND_CHANNEL: u64 = 4444;
const MEMBERS: u64 = 30;
/// The first burst message. Message `FIRST + n` comes from member `FIRST + n`.
const FIRST: u64 = 10_000;

struct World {
    db: TestDatabase,
    mock: MockRest,
    origin: String,
    runtime: Arc<CommandRuntime>,
    _guard: CommandDispatchGuard,
}

/// One start of the bot. Only the database outlives it.
fn start_bot(db: &TestDatabase, origin: &str) -> (Arc<CommandRuntime>, CommandDispatchGuard) {
    let lane = PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap();
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        ActionExecutor::with_admission(TOKEN.to_owned(), Some(origin.to_owned()), Arc::new(lane))
            .unwrap(),
        router_with_commands(gates(true, false)),
        GUILD,
        true,
    );
    let vars = HashMap::from(
        [
            ("TWO_AUTOMATIONS", "1"),
            ("TWO_TEXT_COMMANDS", "1"),
            ("TWO_AUTOMOD", "0"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    runtime.initialize_custom_commands_for_test(
        GatewayCommandConfig::from_map_for_activation(GUILD, &vars, true).unwrap(),
    );
    let guard = runtime.dispatch_guard();
    (runtime, guard)
}

impl World {
    /// A bot with `!faq`, a sticky that is due, and a Discord that takes
    /// `delay` for each answer.
    async fn new(delay: Duration) -> Self {
        Self::with_first_answer(delay, delay).await
    }

    async fn with_first_answer(first: Duration, delay: Duration) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("isolated migrated disposable DB");
        two_bot_core::custom_command_service::put(
            db.pool(),
            true,
            GUILD_S,
            "3333",
            &PutCommandInput {
                name: "faq".to_owned(),
                description: "FAQ".to_owned(),
                template: "hello".to_owned(),
                text_trigger: Some("!faq".to_owned()),
            },
            "seed",
            &two_bot_core::now_iso(),
        )
        .await
        .expect("seed custom command");
        assert!(store::put_sticky(
            db.pool(),
            &PutSticky {
                guild_id: GUILD_S,
                channel_id: CHANNEL_S,
                body: "remember this",
                debounce_seconds: 5,
                enabled: true,
                actor_id: "77",
                now_ms: now_millis_for_test(),
            },
        )
        .await
        .expect("seed due sticky"));

        let answer = |delay| RestResponse {
            status: 200,
            body: None,
            delay,
        };
        let script = std::iter::once(answer(first))
            .chain((0..200).map(|_| answer(delay)))
            .collect();
        let (mock, origin) = MockRest::start_script(script).await;
        let (runtime, _guard) = start_bot(&db, &origin);
        Self {
            db,
            mock,
            origin,
            runtime,
            _guard,
        }
    }

    /// The bot stops where it is and starts again. The call that it was making
    /// left the lane held, which ends by itself only after a minute.
    async fn restart(&mut self) {
        let (runtime, guard) = start_bot(&self.db, &self.origin);
        drop(std::mem::replace(&mut self._guard, guard));
        self.runtime = runtime;
        sqlx::query("DELETE FROM public.discord_send_admission")
            .execute(self.db.pool())
            .await
            .expect("free the lane");
    }

    /// Another Discord call of the bot that has the lane until it completes.
    async fn hold_lane(&self) -> AdmissionPermit {
        PgSendAdmission::new(self.db.pool().clone(), TOKEN)
            .unwrap()
            .admit()
            .await
            .expect("the lane is free")
    }

    /// One message as the gateway hands it over. False if the bot dropped it.
    fn receive(&self, id: u64, channel: u64, content: &str) -> bool {
        self.receive_from(id, id, channel, content)
    }

    fn receive_from(&self, member: u64, id: u64, channel: u64, content: &str) -> bool {
        let mut message = message(id, channel, false, Some(GUILD));
        message.id = Id::new(id);
        message.author.id = Id::new(member);
        message.content = content.to_owned();
        let event = Event::MessageCreate(Box::new(MessageCreate {
            channel_type: None,
            message,
        }));
        let received_at = two_bot_core::now_iso();
        self.runtime
            .dispatch_received(&event, true, Instant::now(), &received_at)
    }

    /// `count` members use `!faq` before the bot gets to any of them.
    fn burst(&self, count: u64) -> usize {
        (FIRST..FIRST + count)
            .filter(|id| self.receive(*id, COMMAND_CHANNEL, "!faq"))
            .count()
    }

    /// The stored result per burst message, once there are `count` or the
    /// longest possible wait is over.
    async fn results(&self, count: u64) -> HashMap<u64, String> {
        let end = Instant::now() + Duration::from_secs(12);
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, concat_ws('/', outcome, reason) FROM automation_audit_log
                 WHERE id LIKE 'custom:text:result:%'",
            )
            .fetch_all(self.db.pool())
            .await
            .expect("text command results");
            if rows.len() as u64 >= count || Instant::now() >= end {
                return rows
                    .into_iter()
                    .map(|(id, result)| (id.rsplit(':').next().unwrap().parse().unwrap(), result))
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until `count` commands have an attempt row, and returns the reasons.
    async fn attempts(&self, count: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(4);
        loop {
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT reason FROM automation_audit_log
                 WHERE action = 'command.text_attempt' ORDER BY reason",
            )
            .fetch_all(self.db.pool())
            .await
            .expect("text command attempts");
            if rows.len() >= count || Instant::now() >= end {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// How often each burst message was answered.
    async fn answers(&self) -> HashMap<u64, usize> {
        let mut answers = HashMap::new();
        for post in self.mock.posts_to("/channels/4444/messages").await {
            let body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
            *answers.entry(body["nonce"].as_u64().unwrap()).or_default() += 1;
        }
        answers
    }

    /// Every member got one answer, or none and a record that says so.
    async fn assert_accounted_for(&self, count: u64) -> usize {
        let results = self.results(count).await;
        let answers = self.answers().await;
        let wrong: Vec<_> = (FIRST..FIRST + count)
            .map(|id| (id, answers.get(&id).copied(), results.get(&id)))
            .filter(|(_, answers, result)| {
                !matches!(
                    (answers, result.map(|result| result.as_str())),
                    (Some(1), Some("ok")) | (None, Some("failed/not_sent"))
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {count} members (message, answers, record): {wrong:?}",
            wrong.len()
        );
        answers.len()
    }

    /// What the bot recorded for a message in the sticky channel.
    async fn sticky_runs(&self, count: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT outcome FROM automation_audit_log WHERE action = 'sticky.run'
                 ORDER BY created_at, id",
            )
            .fetch_all(self.db.pool())
            .await
            .expect("sticky audit rows");
            if rows.len() >= count || Instant::now() >= end {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn close(self) {
        drop(self._guard);
        drop(self.runtime);
        self.mock.shutdown().await;
        self.db
            .close()
            .await
            .expect("drop only the owned test database");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thirty_members_at_once_are_all_answered_once() {
    let world = World::new(Duration::from_millis(5)).await;
    world.burst(MEMBERS);
    assert_eq!(world.assert_accounted_for(MEMBERS).await, MEMBERS as usize);
    world.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_that_discord_answers_slowly_leaves_a_record_for_every_member() {
    let world = World::new(Duration::from_millis(100)).await;
    world.burst(MEMBERS);
    let answered = world.assert_accounted_for(MEMBERS).await;
    assert!(answered > 0, "nobody was answered");
    world.close().await;
}

/// Discord drops a slash command that is not acknowledged within 3 seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_commands_are_acknowledged_during_a_burst() {
    let world = World::new(Duration::from_millis(100)).await;
    world.burst(MEMBERS);
    for id in 1..=5 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let response = crate::command_runtime::ephemeral("hello");
        let sent = world
            .runtime
            .executor()
            .answer_interaction(
                id,
                "token",
                &response,
                two_bot_discord::LanePolicy::InteractionCallbackSince(Instant::now()),
            )
            .await;
        assert!(sent.is_ok(), "slash command {id}: {sent:?}");
    }
    world.assert_accounted_for(MEMBERS).await;
    world.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_lane_drops_no_command_and_no_unrelated_message() {
    let world = World::new(Duration::ZERO).await;
    let other_call = world.hold_lane().await;

    world.burst(MEMBERS);
    assert!(
        world.receive(1, CHANNEL, "good morning"),
        "the burst made the bot drop an unrelated message"
    );
    // It was handled. The lane stayed busy for longer than a sticky waits.
    assert_eq!(world.sticky_runs(1).await, ["post_failed"]);
    assert_eq!(world.assert_accounted_for(MEMBERS).await, 0);

    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    assert!(world.receive(2, CHANNEL, "good evening"));
    assert_eq!(world.sticky_runs(2).await, ["post_failed", "ok"]);
    assert!(world.answers().await.is_empty(), "no answer comes late");
    world.close().await;
}

/// The bot stops while Discord has one answer and the other members wait. Discord
/// then repeats every message, as it does for events after the last checkpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_answers_who_was_waiting_and_repeats_no_uncertain_answer() {
    let mut world = World::with_first_answer(Duration::from_secs(30), Duration::ZERO).await;
    world.burst(MEMBERS);
    world.attempts(MEMBERS as usize).await;
    let end = Instant::now() + Duration::from_secs(4);
    while world.answers().await.is_empty() && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let uncertain = world.answers().await;
    assert_eq!(uncertain.len(), 1, "Discord has exactly one answer");

    world.restart().await;
    let attempts = world.attempts(MEMBERS as usize).await;
    world.burst(MEMBERS);
    let results = world.results(MEMBERS - 1).await;
    let answers = world.answers().await;
    let unanswered = (FIRST..FIRST + MEMBERS)
        .filter(|id| !answers.contains_key(id))
        .count();
    assert_eq!(unanswered, 0, "members without an answer: {results:?}");
    assert!(answers.values().all(|sent| *sent == 1), "{answers:?}");
    for id in uncertain.keys() {
        assert_eq!(results.get(id), None, "an unknown outcome stays unknown");
    }
    let count = |reason| attempts.iter().filter(|found| *found == reason).count();
    assert_eq!(
        (count("queued"), count("delivery_pending")),
        (MEMBERS as usize - 1, 1),
        "the records tell an unsent answer from an uncertain one"
    );
    world.close().await;
}

/// Refused messages, as the Worker's alert rule reads them.
fn refused_messages() -> u64 {
    two_bot_core::metrics::global()
        .render(None)
        .lines()
        .find_map(|line| line.strip_prefix("two_bot_dispatch_drops_total{lane=\"messages\"} "))
        .and_then(|value| value.parse().ok())
        .expect("the messages drop series")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_over_the_limit_is_counted_and_leaves_room_for_other_messages() {
    let world = World::new(Duration::ZERO).await;
    let other_call = world.hold_lane().await;
    let limit = DISPATCH_LIMITS[LANE_TEXT_COMMANDS];
    let refused = refused_messages();

    assert_eq!(world.burst(limit as u64 + 5), limit);
    assert_eq!(world.runtime.lane_in_flight(LANE_TEXT_COMMANDS), limit);
    assert_eq!(world.runtime.dispatch_drops_total(LANE_TEXT_COMMANDS), 5);
    assert!(refused_messages() >= refused + 5, "refusals are counted");

    assert!(world.receive(1, CHANNEL, "good morning"));
    assert_eq!(world.sticky_runs(1).await, ["post_failed"]);
    assert_eq!(world.assert_accounted_for(limit as u64).await, 0);
    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    world.close().await;
}

/// The database is stuck for some members only, and they keep on sending commands: 40 a
/// second each. A refused one keeps its slot until it has read the channel's sticky, so
/// at a much higher rate the slots run out while few connections are free.
async fn stalled_members_leave_room(stalled: u64) {
    const EACH: u64 = 70;
    let world = World::new(Duration::ZERO).await;
    let other_pool = world.db.independent_pool().await.unwrap();
    let mut stuck = other_pool.begin().await.unwrap();
    for member in 1..=stalled {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("custom:text:attempt:{GUILD_S}:{member}"))
            .execute(&mut *stuck)
            .await
            .unwrap();
    }
    let sent_by = |member: u64| (0..EACH).map(move |n| member * 1_000 + n);
    let mut most = 0;
    for n in 0..EACH {
        for member in 1..=stalled {
            world.receive_from(member, member * 1_000 + n, COMMAND_CHANNEL, "!faq");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        most = most.max(world.runtime.lane_in_flight(LANE_TEXT_COMMANDS));
    }
    let refused = world.runtime.dispatch_drops_total(LANE_TEXT_COMMANDS);

    let taken = world.burst(5);
    let results = world.results(5).await;
    let answers = world.answers().await;
    let answered = (FIRST..FIRST + 5)
        .filter(|id| results.get(id).is_some_and(|result| result == "ok"))
        .filter(|id| answers.get(id) == Some(&1))
        .count();
    assert_eq!(
        (refused, taken, answered),
        (0, 5, 5),
        "dropped messages, and other members taken and answered. {most} slots were in use"
    );

    stuck.commit().await.unwrap();
    let end = Instant::now() + Duration::from_secs(8);
    while world.runtime.lane_in_flight(LANE_TEXT_COMMANDS) > 0 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let answers = world.answers().await;
    for member in 1..=stalled {
        let got: usize = sent_by(member).filter_map(|id| answers.get(&id)).sum();
        assert_eq!(got, 1, "answers for stalled member {member}");
    }
    other_pool.close().await;
    world.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_member_leaves_room_for_the_others() {
    stalled_members_leave_room(1).await;
}

/// They hold four of the five database connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_stalled_members_leave_room_for_the_others() {
    stalled_members_leave_room(4).await;
}
