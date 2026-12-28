//! A reminder follows Discord's event list, not a stored copy that is minutes
//! or hours old, and a list that can't be read does not cost the reminder.
//! Requests use the durable send lane, as in production. Discord and the
//! database are disposable doubles.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use two_bot_core::{
    event_instance_store::lock_guild,
    now_iso, put_scheduled,
    rsvp::{RsvpRecord, RsvpStatus},
    rsvp_store::put_rsvp,
    send_admission::{
        AdmissionError, AdmissionFuture, AdmissionPermit, PgSendAdmission, SendAdmission,
        SendCompletion, SendCooldown, TokenKey,
    },
    ScheduledWrite,
};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::{
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
    website_jobs::snapshot_events_once,
};

const GUILD: &str = "3333";
const EVENT: &str = "1546451670500642999";
const OTHER: &str = "1546451670500643000";
const THIRD: &str = "1546451670500643001";
const CHANNEL: &str = "1546451670500642111";
const MEMBER: &str = "1546451670500642888";
const FIXTURE_BOT: &str = "synthetic-reminder-test-bot";
const MINUTE: u64 = 60_000;
const LIST: &str = "read the event list";
const REMINDER: &str = "Event reminder: Games night starts soon.\n<@1546451670500642888>";
const OTHER_REMINDER: &str = "Event reminder: Quiz night starts soon.\n<@1546451670500642888>";

struct Server {
    guild: &'static str,
    db: TestDatabase,
    discord: MockRest,
    events: Arc<Mutex<ScriptedResponse>>,
    lane: PgSendAdmission,
    context: Context,
    shutdown: watch::Sender<bool>,
}

fn event(guild: &str, starts_at: u64, status: u8) -> Value {
    json!([{
        "id": EVENT, "guild_id": guild, "name": "Games night", "channel_id": CHANNEL,
        "scheduled_start_time": format_iso_ms(starts_at), "status": status,
    }])
}

/// The audit rows of one reminder that was sent.
fn posted() -> [(String, String); 3] {
    [
        ("rsvp.reminder", "posted"),
        ("rsvp.reminder_attempt", "unknown"),
        ("rsvp.reminder_start", "claimed"),
    ]
    .map(|(action, outcome)| (action.to_owned(), outcome.to_owned()))
}

impl Server {
    /// An event with one attendee that starts in ten minutes, as the last poll stored it.
    /// The bot remembers a rate limit per route, so such a test needs its own guild.
    async fn with_due_event(guild: &'static str) -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP event reminder refresh: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable database");
        let listed = event(guild, now_ms() + 10 * MINUTE, 1);
        let events = Arc::new(Mutex::new(ScriptedResponse::json(200, listed)));
        let list = events.clone();
        let discord = MockRest::with_responder(move |request: &RestRequest| {
            if request.method == "POST" {
                return ScriptedResponse::json(200, json!({"id": "9001"}));
            }
            list.lock().expect("event list").clone()
        })
        .await;
        crate::gateway::ensure_crypto_provider();
        let lane = PgSendAdmission::new(db.pool().clone(), FIXTURE_BOT).expect("send lane");
        let rest = ActionExecutor::with_admission(
            FIXTURE_BOT.to_owned(),
            Some(discord.origin()),
            Arc::new(lane.clone()),
        )
        .expect("governed executor");
        let context = Context::for_tests(url, db.pool().clone(), rest, guild.to_owned());
        let server = Self {
            guild,
            db,
            discord,
            events,
            lane,
            context,
            shutdown: watch::channel(false).0,
        };
        server.poll_runs().await;
        server.member_goes_to(EVENT).await;
        Some(server)
    }

    async fn member_goes_to(&self, event: &str) {
        put_rsvp(
            self.db.pool(),
            &RsvpRecord {
                guild_id: self.guild.to_owned(),
                event_id: event.to_owned(),
                user_id: MEMBER.to_owned(),
                status: RsvpStatus::Going,
                responded_at: now_iso(),
            },
        )
        .await
        .expect("store the RSVP");
    }

    /// The last poll stored these events, each with the time until it starts. The member goes
    /// to all of them. Gives back what Discord listed.
    async fn has_events(&self, events: &[(&str, u64)]) -> Value {
        let listed = events.iter().map(|(id, starts_in)| {
            let mut listed = event(self.guild, now_ms() + starts_in, 1)[0].take();
            if *id != EVENT {
                listed["id"] = json!(id);
                listed["name"] = json!("Quiz night");
            }
            listed
        });
        let listed: Value = listed.collect();
        self.discord_now_lists(listed.clone());
        self.poll_runs().await;
        for (id, _) in events {
            self.member_goes_to(id).await;
        }
        listed
    }

    fn discord_now_lists(&self, events: Value) {
        self.discord_now_answers(ScriptedResponse::json(200, events));
    }

    fn discord_now_answers(&self, answer: ScriptedResponse) {
        *self.events.lock().expect("event list") = answer;
    }

    async fn poll_runs(&self) {
        snapshot_events_once(
            self.db.pool(),
            &self.context.rest,
            self.guild,
            &self.shutdown.subscribe(),
            &now_iso(),
        )
        .await
        .expect("the poll stores the events");
    }

    async fn scheduler_runs(&self) {
        run(&self.context, &self.shutdown.subscribe())
            .await
            .expect("scheduler run");
    }

    /// Every request after the first poll: a read of the list, or the text of a message.
    fn requests(&self) -> Vec<String> {
        let requests = self.discord.requests().into_iter().skip(1);
        requests
            .map(|request| {
                if request.method == "GET" {
                    return LIST.to_owned();
                }
                let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
                body["content"].as_str().expect("content").to_owned()
            })
            .collect()
    }

    fn reminders(&self) -> usize {
        let requests = self.requests();
        requests.iter().filter(|text| *text == REMINDER).count()
    }

    /// The reminder's rows in the audit log, which allow no second attempt.
    async fn attempts(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT action, outcome FROM automation_audit_log
              WHERE guild_id = $1 AND target_key = $2 ORDER BY action",
        )
        .bind(self.guild)
        .bind(EVENT)
        .fetch_all(self.db.pool())
        .await
        .expect("audit rows")
    }

    async fn lane_is_free_again(&self) {
        let waited = tokio::time::Instant::now();
        while !self.context.rest.send_lane_is_free().await {
            assert!(
                waited.elapsed() < Duration::from_secs(15),
                "lane stays held"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn close(self) {
        self.discord.shutdown().await;
        self.db.close().await.expect("verified teardown");
    }
}

#[tokio::test]
async fn an_event_cancelled_since_the_last_poll_reminds_nobody() {
    for cancelled in [json!([]), event(GUILD, now_ms() + 10 * MINUTE, 4)] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        server.discord_now_lists(cancelled);
        server.scheduler_runs().await;
        assert_eq!(server.requests(), [LIST]);
        server.close().await;
    }
}

#[tokio::test]
async fn an_event_moved_since_the_last_poll_is_reminded_at_its_new_time_only() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    server.discord_now_lists(event(GUILD, now_ms() + 24 * 60 * MINUTE, 1));
    server.scheduler_runs().await;
    assert_eq!(server.reminders(), 0);

    server.discord_now_lists(event(GUILD, now_ms() + 5 * MINUTE, 1));
    server.poll_runs().await;
    server.scheduler_runs().await;
    assert_eq!(server.reminders(), 1);
    server.close().await;
}

/// The stored events still remind when Discord refuses the list. One read is enough for all
/// events that are due, also for one that waits for the next run, which sends two at most.
#[tokio::test]
async fn an_unreadable_event_list_keeps_the_reminders_and_one_read_is_enough() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let due = [
        (EVENT, 5 * MINUTE),
        (OTHER, 6 * MINUTE),
        (THIRD, 7 * MINUTE),
    ];
    server.has_events(&due).await;
    server.discord_now_answers(ScriptedResponse::status(403));
    server.scheduler_runs().await;
    let mut requests = vec![LIST, LIST, REMINDER, OTHER_REMINDER];
    assert_eq!(server.requests(), requests, "the poll comes first");

    requests.push(OTHER_REMINDER);
    for _ in 0..2 {
        server.scheduler_runs().await;
        assert_eq!(server.requests(), requests);
    }
    server.close().await;
}

/// The unanswered read still holds the send lane when the scheduler stops waiting for it.
/// A reminder sent then is refused, and it has only one attempt.
#[tokio::test]
async fn an_unanswered_event_list_delays_the_reminder_until_the_lane_is_free() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let late = ScriptedResponse::json(200, json!([])).delayed(Duration::from_secs(30));
    server.discord_now_answers(late);
    server.scheduler_runs().await;
    if server.reminders() == 0 {
        assert_eq!(server.attempts().await, []);
        server.lane_is_free_again().await;
        server.scheduler_runs().await;
    }
    assert_eq!(server.requests()[0], LIST, "the reminder skipped the read");
    assert_eq!(server.reminders(), 1);
    assert_eq!(server.attempts().await, posted());
    server.close().await;
}

/// Discord answered, but the database is busy and keeps the old events. The answer decides: the
/// event that it lists is reminded, and the cancelled one is not, not even when it is about
/// to start.
#[tokio::test]
async fn an_event_list_that_cannot_be_saved_still_decides() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let events = [(OTHER, 125_000), (EVENT, 10 * MINUTE)];
    let listed = server.has_events(&events).await;
    server.discord_now_lists(json!([listed[1]]));
    let mut busy = server.db.pool().begin().await.expect("other writer");
    lock_guild(&mut busy, GUILD).await.expect("hold the events");
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, LIST, REMINDER]);
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, LIST, REMINDER, LIST]);
    busy.rollback().await.expect("free the events");
    server.close().await;
}

/// A failed read says nothing about an event whose reminder was not due then, because only a
/// later poll added the event or because nobody had signed up yet.
#[tokio::test]
async fn an_event_that_became_due_after_a_failed_read_gets_its_own_read() {
    for added_later in [true, false] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        let mut requests = vec![LIST, LIST, REMINDER];
        let mut events = vec![(EVENT, 5 * MINUTE)];
        if !added_later {
            events.push((OTHER, 8 * MINUTE));
        }
        server.has_events(&events).await;
        if !added_later {
            sqlx::query("DELETE FROM event_rsvps WHERE event_id = $1")
                .bind(OTHER)
                .execute(server.db.pool())
                .await
                .expect("nobody signed up");
        }
        server.discord_now_answers(ScriptedResponse::status(403));
        server.scheduler_runs().await;
        assert_eq!(server.requests(), requests);

        if added_later {
            server.has_events(&[(OTHER, 8 * MINUTE)]).await;
            requests.push(LIST);
        } else {
            server.member_goes_to(OTHER).await;
        }
        server.discord_now_lists(json!([]));
        server.scheduler_runs().await;
        requests.push(LIST);
        assert_eq!(server.requests(), requests);
        server.close().await;
    }
}

/// A rate limit on the list pauses every request of the bot. The reminder waits for the end
/// of the pause and does not read the list again, which could start the next pause. A
/// scheduled message of the same run goes out before the read.
#[tokio::test]
async fn a_rate_limited_event_list_delays_only_the_reminder() {
    const LIMITED_GUILD: &str = "3334";
    let Some(server) = Server::with_due_event(LIMITED_GUILD).await else {
        return;
    };
    let scheduled = ScheduledWrite {
        id: "standup".to_owned(),
        guild_id: LIMITED_GUILD.to_owned(),
        channel_id: CHANNEL.to_owned(),
        body: "standup".to_owned(),
        next_run_at: now_iso(),
        interval_seconds: None,
        enabled: true,
        created_by: MEMBER.to_owned(),
        created_at: now_iso(),
        updated_by: MEMBER.to_owned(),
        updated_at: now_iso(),
    };
    put_scheduled(server.db.pool(), &scheduled)
        .await
        .expect("store the scheduled message");
    server.discord_now_answers(ScriptedResponse::rate_limited(30.0, "30"));
    for _ in 0..2 {
        server.scheduler_runs().await;
        assert_eq!(server.requests(), ["standup", LIST]);
        assert_eq!(server.attempts().await, []);
    }

    sqlx::query("UPDATE public.discord_send_admission SET hold_until_ms = 0")
        .execute(server.db.pool())
        .await
        .expect("end the pause");
    server.scheduler_runs().await;
    assert_eq!(server.requests(), ["standup", LIST, REMINDER]);
    assert_eq!(server.attempts().await, posted());
    server.close().await;
}

/// A pause held the first reminder back. Another event that is due by now must not start the
/// next read, and with it the next pause, before that reminder went out. The client repeats a
/// read by itself after a shorter pause than this one.
#[tokio::test]
async fn a_reminder_that_was_held_back_goes_out_before_the_next_read() {
    const LIMITED_GUILD: &str = "3335";
    let Some(server) = Server::with_due_event(LIMITED_GUILD).await else {
        return;
    };
    let events = [(EVENT, 10 * MINUTE), (OTHER, 20 * MINUTE)];
    server.has_events(&events).await;
    server.discord_now_answers(ScriptedResponse::rate_limited(12.0, "12"));
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, LIST], "the poll, the read");
    assert_eq!(server.attempts().await, []);

    sqlx::query("INSERT INTO guild_event_tools (guild_id, lead_minutes) VALUES ($1, 30)")
        .bind(LIMITED_GUILD)
        .execute(server.db.pool())
        .await
        .expect("make the other event due");
    server.lane_is_free_again().await;
    server.discord_now_answers(ScriptedResponse::rate_limited(90.0, "90"));
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, LIST, REMINDER]);
    assert_eq!(server.attempts().await, posted());
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, LIST, REMINDER, LIST]);
    server.close().await;
}

/// Another request has the lane. The reminder waits, and reads the list after that.
#[tokio::test]
async fn a_reminder_that_waited_for_the_lane_follows_the_current_list() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let other = server.lane.admit().await.expect("take the lane");
    server.scheduler_runs().await;
    assert_eq!(server.requests(), Vec::<String>::new());
    assert_eq!(server.attempts().await, []);

    other.complete(None).await.expect("give the lane back");
    server.discord_now_lists(json!([]));
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST]);
    server.close().await;
}

/// A slow answer to a new read, or the pause that Discord asks for in it, could last until the
/// event has started, and then no reminder goes out. So an event that is about to start is
/// reminded from the stored event. With more than two minutes left, there is time for both.
#[tokio::test]
async fn an_event_about_to_start_is_reminded_before_the_list_is_read() {
    for (starts_in, requests) in [
        (8_000, [LIST, REMINDER]),
        (110_000, [LIST, REMINDER]),
        (130_000, [LIST, LIST]),
    ] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        server.has_events(&[(EVENT, starts_in)]).await;
        server.discord_now_lists(json!([]));
        server.scheduler_runs().await;
        assert_eq!(server.requests(), requests, "the poll comes first");
        server.close().await;
    }
}

#[tokio::test]
async fn the_last_tick_waits_for_a_server_lookup() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    server.discord_now_lists(event(GUILD, now_ms() + 8_000, 1));
    server.poll_runs().await;
    server.discord_now_answers(
        ScriptedResponse::json(200, json!([])).delayed(Duration::from_millis(500)),
    );

    let (lookup, ()) = tokio::join!(server.context.rest.servers(), async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.requests().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("server lookup reached Discord");
        server.scheduler_runs().await;
    });
    lookup.expect("server lookup");
    assert_eq!(server.reminders(), 1);
    assert_eq!(server.attempts().await, posted());
    server.close().await;
}

/// A 60-second cooldown set just after the first tick still holds the lane
/// at second 60. Recreate the remaining pause with five seconds to start, and with
/// 17, when the next tick would leave only two.
#[tokio::test]
async fn the_last_tick_waits_for_a_cooldown_that_ends_before_the_event() {
    for starts_in in [5_000, 17_000] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        server.has_events(&[(EVENT, starts_in)]).await;
        server
            .lane
            .extend(SendCooldown::FiniteMs(500))
            .await
            .expect("cooldown");

        server.scheduler_runs().await;
        assert_eq!(server.reminders(), 1);
        assert_eq!(server.attempts().await, posted());
        server.scheduler_runs().await;
        assert_eq!(server.requests(), [LIST, REMINDER]);
        server.close().await;
    }
}

/// The lane reopens after the first event has started. The second one still has time, but the
/// next tick would come after its start.
#[tokio::test]
async fn an_event_that_ran_out_of_time_does_not_cost_the_next_one_its_reminder() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    server.has_events(&[(OTHER, 2_000), (EVENT, 12_000)]).await;
    server
        .lane
        .extend(SendCooldown::FiniteMs(3_000))
        .await
        .expect("cooldown");

    server.scheduler_runs().await;
    assert_eq!(
        server.requests(),
        [LIST, REMINDER],
        "the poll, the reminder"
    );
    assert_eq!(server.attempts().await, posted());
    server.close().await;
}

/// A lane that is disturbed at one claim: its store fails, or another request takes the lane
/// just before and keeps it for a while.
#[derive(Debug, Clone)]
struct DisturbedLane {
    lane: PgSendAdmission,
    claims_before: Arc<AtomicUsize>,
    other_request: Option<Duration>,
}

impl SendAdmission for DisturbedLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async move {
            let before = self.claims_before.fetch_sub(1, Ordering::SeqCst);
            if before == 0 {
                let Some(takes) = self.other_request else {
                    return Err(AdmissionError::Storage);
                };
                let other = self.lane.admit().await?;
                tokio::spawn(async move {
                    tokio::time::sleep(takes).await;
                    other.complete(None).await
                });
            }
            self.lane.admit().await
        })
    }
}

impl Server {
    /// Disturb the claim of the lane that comes after so many others.
    fn disturb_lane(&mut self, claims_before: usize, other_request: Option<Duration>) {
        let lane = DisturbedLane {
            lane: self.lane.clone(),
            claims_before: Arc::new(AtomicUsize::new(claims_before)),
            other_request,
        };
        self.context.rest = ActionExecutor::with_admission(
            FIXTURE_BOT.to_owned(),
            Some(self.discord.origin()),
            Arc::new(lane),
        )
        .expect("governed executor");
    }
}

#[tokio::test]
async fn the_last_tick_checks_the_lane_again_after_a_failed_check() {
    let Some(mut server) = Server::with_due_event(GUILD).await else {
        return;
    };
    server.has_events(&[(EVENT, 8_000)]).await;
    server.disturb_lane(0, None);
    server.scheduler_runs().await;
    assert_eq!(
        server.requests(),
        [LIST, REMINDER],
        "the poll, the reminder"
    );
    server.close().await;
}

/// Another request takes the lane between the last check and the reminder. The lane refuses
/// the reminder, so it never reached Discord and may go out later: in the next run, or in the
/// same one if that could be too late.
#[tokio::test]
async fn a_reminder_that_the_lane_refused_goes_out_later() {
    for (starts_in, claims_before, sent_in_the_same_run) in [
        (10 * MINUTE, 3, false), // the check, the read and the check before the reminder
        (10_000, 1, true),       // the check before the reminder
    ] {
        let Some(mut server) = Server::with_due_event(GUILD).await else {
            return;
        };
        server.has_events(&[(EVENT, starts_in)]).await;
        server.disturb_lane(claims_before, Some(Duration::from_secs(1)));
        server.scheduler_runs().await;
        assert_eq!(server.reminders(), usize::from(sent_in_the_same_run));
        if !sent_in_the_same_run {
            assert_eq!(server.attempts().await, [], "the attempt is given back");
            server.lane_is_free_again().await;
            server.scheduler_runs().await;
        }
        server.scheduler_runs().await;
        assert_eq!(server.reminders(), 1);
        assert_eq!(server.attempts().await, posted());
        server.close().await;
    }
}

/// Another event that is due in the same run has time for the read, so it still follows
/// Discord's current list.
#[tokio::test]
async fn an_event_about_to_start_does_not_skip_the_read_for_another_event() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let events = [(EVENT, 30_000), (OTHER, 10 * MINUTE)];
    server.has_events(&events).await;
    server.discord_now_lists(json!([]));
    server.scheduler_runs().await;
    assert_eq!(
        server.requests(),
        [LIST, REMINDER],
        "the poll, the reminder"
    );
    server.scheduler_runs().await;
    assert_eq!(server.requests(), [LIST, REMINDER, LIST]);
    server.close().await;
}

/// A lane that stops once, before it gives its permit or before it takes it back.
#[derive(Debug, Clone)]
struct SlowLane {
    lane: PgSendAdmission,
    stops_with_permit: bool,
    stopped: Arc<Notify>,
    go: Arc<Notify>,
}

struct SlowPermit(AdmissionPermit, SlowLane);

impl SlowLane {
    async fn stop(&self) {
        self.stopped.notify_one();
        self.go.notified().await;
    }
}

impl SendAdmission for SlowLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async move {
            let permit = self.lane.admit().await?;
            if !self.stops_with_permit {
                self.stop().await;
            }
            Ok(AdmissionPermit::new(Box::new(SlowPermit(
                permit,
                self.clone(),
            ))))
        })
    }
}

impl SendCompletion for SlowPermit {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            let Self(permit, lane) = *self;
            if lane.stops_with_permit {
                lane.stop().await;
            }
            permit.complete(cooldown).await
        })
    }
}

/// The supervisor cancels a run on a timeout or a shutdown. If that hits the check of the
/// lane, the lane must still come back at once and not when its lease ends after a minute.
#[tokio::test]
async fn a_run_cancelled_during_the_lane_check_gives_the_lane_back() {
    for stops_with_permit in [false, true] {
        let Some(mut server) = Server::with_due_event(GUILD).await else {
            return;
        };
        let slow = SlowLane {
            lane: server.lane.clone(),
            stops_with_permit,
            stopped: Arc::default(),
            go: Arc::default(),
        };
        let normal = std::mem::replace(
            &mut server.context.rest,
            ActionExecutor::with_admission(
                FIXTURE_BOT.to_owned(),
                Some(server.discord.origin()),
                Arc::new(slow.clone()),
            )
            .expect("governed executor"),
        );
        tokio::select! {
            () = server.scheduler_runs() => panic!("the check of the lane did not stop"),
            () = slow.stopped.notified() => {}
        }
        slow.go.notify_one();
        server.context.rest = normal;
        server.lane_is_free_again().await;
        server.scheduler_runs().await;
        assert_eq!(server.requests(), [LIST, REMINDER]);
        server.close().await;
    }
}
