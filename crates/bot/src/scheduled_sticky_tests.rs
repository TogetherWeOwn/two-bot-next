//! #3646: a sticky ends up below a confirmed scheduled message without a member's message.
//!
//! The ticker, the message handler, the send lane and the database are the real ones. Only
//! Discord is a loopback double.

use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

use serde_json::{json, Value};
use tokio::time::Instant;
use twilight_model::gateway::event::Event;
use two_bot_core::{
    put_scheduled,
    router::RouterGates,
    send_admission::{
        AdmissionError, AdmissionFuture, AdmissionPermit, PgSendAdmission, SendAdmission, TokenKey,
    },
    sticky::{store, ActivityOutcome, PutSticky},
    ScheduledWrite,
};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::{
    command_runtime::{router_with_commands, CommandRuntime},
    command_runtime_tests::message,
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
};

const GUILD: u64 = 3333;
const GUILD_S: &str = "3333";
const CHANNEL: u64 = 4444;
const CHANNEL_S: &str = "4444";
/// The ticker gets to this channel first.
const FIRST_S: &str = "4443";
const TOKEN: &str = "scheduled-sticky-token";
/// The sticky that is in the channel when a test starts.
const OLD: u64 = 9_000_000_000_000_000_000;
const STICKY: &str = "rules";
const EVENT: &str = "event tonight";
const SECOND: u64 = 1_000;

#[derive(Clone, Copy)]
enum Fault {
    /// Discord refuses the post.
    Refused,
    RateLimited,
    /// Discord posts the message, but the bot gets an error.
    AnswerLost,
}

#[derive(Default)]
struct Channel {
    issued: u64,
    /// The messages in the channel, oldest first.
    live: Vec<(u64, String)>,
    /// Every post the bot sent, also a failed one.
    sent: Vec<(Instant, String)>,
    deleted: Vec<u64>,
    /// How many of the next deletes Discord answers with 429.
    limited_deletes: usize,
    faults: HashMap<&'static str, VecDeque<Fault>>,
    answer_delay: Duration,
}

#[derive(Clone, Default)]
struct Discord(Arc<Mutex<Channel>>);

impl Discord {
    fn answer(&self, request: &RestRequest) -> ScriptedResponse {
        let mut channel = self.0.lock().unwrap();
        let Some(path) = request.path.strip_prefix("/api/v10/channels/4444/messages") else {
            assert!(request.path.contains(FIRST_S), "{}", request.path);
            channel.issued += 1;
            let id = OLD + channel.issued;
            return ScriptedResponse::json(200, json!({"id": id.to_string()}));
        };
        if request.method == "GET" {
            // A bot that starts looks for a member's message below the sticky.
            return ScriptedResponse::json(200, json!([]));
        }
        if request.method == "DELETE" {
            if channel.limited_deletes > 0 {
                channel.limited_deletes -= 1;
                return ScriptedResponse::rate_limited(0.05, "0.05");
            }
            let gone: u64 = path.trim_start_matches('/').parse().unwrap();
            channel.live.retain(|(id, _)| *id != gone);
            channel.deleted.push(gone);
            return ScriptedResponse::status(204);
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let text = body["content"].as_str().unwrap().to_owned();
        channel.sent.push((Instant::now(), text.clone()));
        let faults = channel.faults.get_mut(text.as_str());
        let fault = faults.and_then(VecDeque::pop_front);
        match fault {
            Some(Fault::Refused) => return ScriptedResponse::status(403),
            Some(Fault::RateLimited) => return ScriptedResponse::rate_limited(0.05, "0.05"),
            Some(Fault::AnswerLost) | None => {}
        }
        channel.issued += 1;
        let id = OLD + channel.issued;
        channel.live.push((id, text));
        if fault.is_some() {
            return ScriptedResponse::status(503);
        }
        ScriptedResponse::json(200, json!({"id": id.to_string()})).delayed(channel.answer_delay)
    }

    fn fail(&self, text: &'static str, faults: &[Fault]) {
        let mut channel = self.0.lock().unwrap();
        channel
            .faults
            .insert(text, faults.iter().copied().collect());
    }

    fn live(&self) -> Vec<(u64, String)> {
        self.0.lock().unwrap().live.clone()
    }

    fn texts(&self) -> Vec<String> {
        self.live().into_iter().map(|(_, text)| text).collect()
    }

    fn last(&self) -> (u64, String) {
        self.live().pop().unwrap()
    }

    fn deleted(&self) -> Vec<u64> {
        self.0.lock().unwrap().deleted.clone()
    }

    fn sent(&self, text: &str) -> usize {
        let channel = self.0.lock().unwrap();
        channel.sent.iter().filter(|(_, sent)| sent == text).count()
    }
}

struct World {
    db: TestDatabase,
    discord: Discord,
    mock: MockRest,
    lane: Arc<PgSendAdmission>,
    rest: ActionExecutor,
    /// The part of the bot that handles gateway messages.
    bot: Arc<CommandRuntime>,
    /// When the test started. The sticky was posted at this time.
    start: u64,
}

impl World {
    async fn new(cooldown: u64) -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP scheduled sticky: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        crate::gateway::ensure_crypto_provider();
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated fixture");
        let discord = Discord::default();
        let old = (OLD, STICKY.to_owned());
        discord.0.lock().unwrap().live.push(old);
        let double = discord.clone();
        let mock = MockRest::with_responder(move |request| double.answer(request)).await;
        let lane = Arc::new(PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap());
        let origin = Some(mock.origin());
        let rest = ActionExecutor::with_admission(TOKEN.to_owned(), origin, lane.clone()).unwrap();
        let gates = RouterGates {
            configured_guild: Some(GUILD),
            scorecard: false,
            automations: true,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        };
        let router = router_with_commands(gates);
        let bot = CommandRuntime::new(db.pool().clone(), rest.clone(), router, GUILD, true);
        let world = Self {
            db,
            discord,
            mock,
            lane,
            rest,
            bot,
            start: now_ms(),
        };
        world.set_sticky(cooldown, world.start).await;
        world.sticky_was_posted(CHANNEL_S).await;
        Some(world)
    }

    async fn sticky_was_posted(&self, channel: &str) {
        sqlx::query(
            "UPDATE sticky_messages
                SET last_message_id = $1, last_posted_at = to_timestamp($2::DOUBLE PRECISION / 1000)
              WHERE channel_id = $3",
        )
        .bind(OLD.to_string())
        .bind(self.start as i64)
        .bind(channel)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    async fn set_sticky(&self, cooldown: u64, at: u64) {
        self.set_sticky_in(CHANNEL_S, cooldown, at).await;
    }

    async fn set_sticky_in(&self, channel: &str, cooldown: u64, at: u64) {
        let sticky = PutSticky {
            guild_id: GUILD_S,
            channel_id: channel,
            body: STICKY,
            debounce_seconds: cooldown,
            enabled: true,
            actor_id: "77",
            now_ms: at as i64,
        };
        store::put_sticky(self.db.pool(), &sticky).await.unwrap();
    }

    async fn schedule(&self, due: u64, every: Option<i64>) {
        self.schedule_in(CHANNEL_S, due, every).await;
    }

    async fn schedule_in(&self, channel: &str, due: u64, every: Option<i64>) {
        let at = format_iso_ms(self.start);
        let message = ScheduledWrite {
            id: format!("scheduled-{channel}"),
            guild_id: GUILD_S.to_owned(),
            channel_id: channel.to_owned(),
            body: EVENT.to_owned(),
            next_run_at: format_iso_ms(due),
            interval_seconds: every,
            enabled: true,
            created_by: "77".to_owned(),
            created_at: at.clone(),
            updated_by: "77".to_owned(),
            updated_at: at,
        };
        assert!(put_scheduled(self.db.pool(), &message).await.unwrap());
    }

    async fn tick(&self, now: u64) {
        let ticked = tick(self.db.pool(), &self.rest, GUILD_S, || now).await;
        ticked.expect("tick");
    }

    /// An unclear send keeps the lane for a minute of the database's own clock.
    async fn free_the_lane(&self) {
        sqlx::query("UPDATE discord_send_admission SET in_flight_since_ms = 1 WHERE in_flight")
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    /// A bot that starts reads the channel. A tick cannot post while that has the lane.
    async fn wait_for_the_first_read(&self) {
        let busy = "SELECT EXISTS (SELECT 1 FROM discord_send_admission WHERE in_flight)";
        let over = async {
            while self.mock.requests().is_empty()
                || sqlx::query_scalar(busy)
                    .fetch_one(self.db.pool())
                    .await
                    .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let over = tokio::time::timeout(Duration::from_secs(10), over).await;
        over.expect("the read ends");
    }

    /// The gateway delivers every message that is in the channel to the bot.
    async fn replay(&self) {
        for (id, _) in self.discord.live() {
            assert_eq!(self.deliver(id, true).await, ActivityOutcome::None);
        }
    }

    async fn deliver(&self, id: u64, from_bot: bool) -> ActivityOutcome {
        let mut message = message(1, CHANNEL, from_bot, Some(GUILD));
        message.id = twilight_model::id::Id::new(id);
        self.bot.on_message(&message).await
    }

    /// The ID the bot saved for its sticky, and whether the sticky is locked.
    async fn saved(&self) -> (Option<String>, bool) {
        sqlx::query_as(
            "SELECT last_message_id, delivery_uncertain FROM sticky_messages WHERE channel_id = $1",
        )
        .bind(CHANNEL_S)
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    /// The channel has one sticky. It is the last message, and the bot saved its ID.
    async fn assert_sticky_is_last(&self) {
        let (id, text) = self.discord.last();
        assert_eq!(text, STICKY, "{:?}", self.discord.live());
        let stickies = |texts: Vec<String>| texts.iter().filter(|text| *text == STICKY).count();
        assert_eq!(stickies(self.discord.texts()), 1);
        assert_eq!(self.saved().await, (Some(id.to_string()), false));
    }

    /// Run a tick that stops at the first channel's sticky, with the later sticky already
    /// chosen. Then do `change`, let the cooldown of a second pass, and let the tick go on.
    async fn tick_with_a_stale_choice(&self, change: impl std::future::Future<Output = ()>) {
        self.set_sticky_in(FIRST_S, 1, self.start).await;
        self.sticky_was_posted(FIRST_S).await;
        let now = self.start + 2 * SECOND;
        self.schedule_in(FIRST_S, now, None).await;
        self.schedule(now, None).await;
        let held = self.hold_sticky(FIRST_S).await;
        let meanwhile = async {
            self.wait_for_a_blocked_query().await;
            change.await;
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            held.commit().await.unwrap();
        };
        tokio::join!(self.tick(now), meanwhile);
    }

    async fn hold_sticky(&self, channel: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut held = self.db.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM sticky_messages WHERE channel_id = $1 FOR UPDATE")
            .bind(channel)
            .execute(&mut *held)
            .await
            .unwrap();
        held
    }

    async fn wait_for_a_blocked_query(&self) {
        let blocked = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(self.db.pool())
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let blocked = tokio::time::timeout(Duration::from_secs(10), blocked).await;
        blocked.expect("the ticker waits for the first sticky");
    }

    async fn sticky_audits(&self) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT outcome, reason FROM automation_audit_log
              WHERE action = 'sticky.run' ORDER BY created_at",
        )
        .fetch_all(self.db.pool())
        .await
        .unwrap()
    }

    async fn close(self) {
        drop(self.bot);
        self.mock.shutdown().await;
        self.db.close().await.unwrap();
    }
}

macro_rules! world {
    ($cooldown:expr) => {
        match World::new($cooldown).await {
            Some(world) => world,
            None => return,
        }
    };
}

/// The steps from the issue.
#[tokio::test]
async fn a_scheduled_message_in_a_quiet_channel_ends_above_the_sticky() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    world.replay().await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(world.discord.texts(), [EVENT, STICKY]);
    world.assert_sticky_is_last().await;
    assert_eq!(world.sticky_audits().await, [("ok".to_owned(), None)]);
    world.close().await;
}

/// The default cooldown is shorter than the ticker's pause, so this tick waits for it.
#[tokio::test]
async fn the_default_cooldown_ends_before_the_sticky_moves() {
    let world = world!(5);
    let now = world.start + 2 * SECOND;
    world.schedule(now, None).await;
    let begun = Instant::now();
    world.tick(now).await;
    world.replay().await;
    assert_eq!(world.discord.texts(), [EVENT, STICKY]);
    let moved = world.discord.0.lock().unwrap().sent[1].0 - begun;
    let cooldown = Duration::from_secs(3);
    assert!(moved >= cooldown, "too early: {moved:?}");
    assert!(moved < cooldown * 2, "too late: {moved:?}");
    world.assert_sticky_is_last().await;
    world.close().await;
}

#[tokio::test]
async fn a_long_cooldown_ends_in_a_later_tick() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    world.tick(world.start + 54 * SECOND).await;
    assert_eq!(world.discord.texts(), [STICKY, EVENT], "in the cooldown");
    world.tick(world.start + 61 * SECOND).await;
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// The sticky moves once per scheduled message, and never because of itself.
#[tokio::test]
async fn the_sticky_never_reposts_itself_over_many_cooldowns() {
    let world = world!(5);
    let first = world.start + 10 * SECOND;
    world.schedule(first, Some(300)).await;
    for round in 1..=3 {
        let run = first + (round - 1) * 300 * SECOND;
        for step in 0..10 {
            world.tick(run + step * 15 * SECOND).await;
            world.replay().await;
            world.assert_sticky_is_last().await;
        }
        assert_eq!(world.discord.sent(EVENT), round as usize);
        assert_eq!(world.discord.sent(STICKY), round as usize);
    }
    world.close().await;
}

#[tokio::test]
async fn two_tickers_repost_once() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.discord.fail(STICKY, &[Fault::RateLimited]);
    world.tick(now).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let later = now + 15 * SECOND;
    tokio::join!(world.tick(later), world.tick(later));
    world.tick(later + 15 * SECOND).await;
    world.assert_sticky_is_last().await;
    let moved = world.sticky_audits().await;
    assert_eq!(moved, [("ok".to_owned(), None)]);
    world.close().await;
}

/// Another bot's message is newer than the sticky, and still nothing moves.
#[tokio::test]
async fn another_bot_moves_nothing() {
    let world = world!(5);
    let other = OLD + 500;
    let live = (other, "from another bot".to_owned());
    world.discord.0.lock().unwrap().live.push(live);
    assert_eq!(world.deliver(other, true).await, ActivityOutcome::None);
    for step in 1..5 {
        world.tick(world.start + step * 15 * SECOND).await;
    }
    assert_eq!(world.discord.sent(STICKY), 0);
    world.close().await;
}

/// A member wrote after the scheduled message, so the sticky is already below both.
#[tokio::test]
async fn a_sticky_that_a_member_moved_stays() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    sqlx::query("UPDATE sticky_messages SET last_posted_at = now() - interval '2 minutes'")
        .execute(world.db.pool())
        .await
        .unwrap();
    let moved = world.deliver(OLD + 500, false).await;
    assert_eq!(moved, ActivityOutcome::Reposted);
    for step in 1..5 {
        world.tick(now + step * 120 * SECOND).await;
    }
    assert_eq!(world.discord.sent(STICKY), 1);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// Only a confirmed scheduled message moves the sticky.
#[tokio::test]
async fn an_unconfirmed_scheduled_message_moves_nothing() {
    for fault in [Fault::AnswerLost, Fault::Refused] {
        let world = world!(5);
        let now = world.start + 10 * SECOND;
        world.schedule(now, None).await;
        world.discord.fail(EVENT, &[fault]);
        for step in 0..5 {
            world.tick(now + step * 60 * SECOND).await;
            world.free_the_lane().await;
        }
        assert_eq!(world.discord.sent(EVENT), 1);
        assert_eq!(world.discord.sent(STICKY), 0);
        world.close().await;
    }
}

/// The sticky may be in the channel, so it is never sent again, also not below the next
/// scheduled message. The lock is in the database, so a restart keeps it.
#[tokio::test]
async fn a_sticky_with_a_lost_answer_stays_locked() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, Some(60)).await;
    world.discord.fail(STICKY, &[Fault::AnswerLost]);
    for step in 0..5 {
        world.tick(now + step * 61 * SECOND).await;
        world.free_the_lane().await;
    }
    assert_eq!(world.discord.sent(EVENT), 5);
    assert_eq!(world.discord.sent(STICKY), 1);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), true));
    let audits = world.sticky_audits().await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "post_failed");
    world.close().await;
}

/// A refusal is not repeated every tick. The next scheduled message gets a new attempt.
#[tokio::test]
async fn a_refused_sticky_waits_for_the_next_scheduled_message() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, Some(300)).await;
    world.discord.fail(STICKY, &[Fault::Refused]);
    for step in 0..10 {
        world.tick(now + step * 15 * SECOND).await;
    }
    assert_eq!(world.discord.sent(STICKY), 1);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    world.tick(now + 301 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 2);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// Nothing was sent, so the next tick tries again.
#[tokio::test]
async fn a_sticky_that_got_no_turn_moves_in_the_next_tick() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    let due = world.start + 61 * SECOND;
    let other_call = world.lane.admit().await.unwrap();
    world.tick(due).await;
    assert_eq!(world.discord.sent(STICKY), 0);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    world.discord.fail(STICKY, &[Fault::RateLimited]);
    world.tick(due + 15 * SECOND).await;
    assert_eq!(world.discord.texts(), [STICKY, EVENT], "rate limited");
    tokio::time::sleep(Duration::from_millis(100)).await;
    world.tick(due + 30 * SECOND).await;
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// #3777: the bot stops while the sticky waits for the send lane, so nothing was sent.
#[tokio::test]
async fn a_stop_while_the_sticky_waits_for_the_lane_leaves_it_open() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    let due = world.start + 61 * SECOND;
    let other_call = world.lane.admit().await.unwrap();
    let claimed = async {
        while !sqlx::query_scalar::<_, bool>("SELECT claim_token IS NOT NULL FROM sticky_messages")
            .fetch_one(world.db.pool())
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = world.tick(due) => panic!("the tick ended before the stop"),
        () = claimed => {}
    }
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    world.tick(due + 15 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 1);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// An administrator sets the sticky again while the bot posts the old one.
#[tokio::test]
async fn a_sticky_changed_during_its_post_is_not_left_twice() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    world.discord.0.lock().unwrap().answer_delay = Duration::from_millis(600);
    let due = world.start + 61 * SECOND;
    let change = async {
        let posting = async {
            while world.discord.sent(STICKY) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let posted = tokio::time::timeout(Duration::from_secs(5), posting).await;
        posted.expect("the sticky is posted");
        world.set_sticky(60, due).await;
    };
    tokio::join!(world.tick(due), change);
    assert_eq!(world.discord.texts(), [STICKY, EVENT]);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    world.tick(due + 15 * SECOND).await;
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// `/sticky` doesn't post. The first post needs a message that is newer than the sticky.
#[tokio::test]
async fn a_new_sticky_ignores_scheduled_messages_from_before_it() {
    let world = world!(5);
    sqlx::query("DELETE FROM sticky_messages")
        .execute(world.db.pool())
        .await
        .unwrap();
    let now = world.start + 10 * SECOND;
    world.schedule(now, Some(300)).await;
    world.tick(now).await;
    world.set_sticky(5, now + 60 * SECOND).await;
    world.tick(now + 90 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 0);
    world.tick(now + 301 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 1);
    let (id, _) = world.discord.last();
    assert_eq!(world.saved().await, (Some(id.to_string()), false));
    world.close().await;
}

/// The ticker chose the sticky, a member moved it, and its next cooldown is over too.
#[tokio::test]
async fn a_sticky_that_moved_after_it_was_chosen_stays() {
    let world = world!(1);
    let member = async {
        // The member's repost uses the real clock.
        let cooldown = (world.start + 1_100).saturating_sub(now_ms());
        tokio::time::sleep(Duration::from_millis(cooldown)).await;
        let moved = world.deliver(OLD + 500, false).await;
        assert_eq!(moved, ActivityOutcome::Reposted);
    };
    world.tick_with_a_stale_choice(member).await;
    assert_eq!(world.discord.sent(STICKY), 1, "only the member's repost");
    assert_eq!(world.discord.deleted(), [OLD]);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// The ticker chose a sticky that an administrator then replaced. The new one is younger
/// than the scheduled message.
#[tokio::test]
async fn a_sticky_that_was_set_after_the_choice_is_not_posted() {
    let world = world!(1);
    let replace = async {
        let removed = store::delete_sticky(world.db.pool(), GUILD_S, CHANNEL_S).await;
        removed.unwrap();
        world.set_sticky(1, world.start + 3 * SECOND).await;
    };
    world.tick_with_a_stale_choice(replace).await;
    assert_eq!(world.discord.sent(STICKY), 0);
    assert_eq!(world.discord.deleted(), [0; 0]);
    assert_eq!(world.saved().await, (None, false));
    world.close().await;
}

/// The real send lane, but another call of the bot takes it after the first send. That
/// call ends when the next send was refused once.
#[derive(Debug)]
struct TakenAfterThePost {
    lane: Arc<PgSendAdmission>,
    sends: AtomicUsize,
    refusals: AtomicUsize,
}

impl SendAdmission for TakenAfterThePost {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async {
            let taken =
                self.sends.load(Ordering::SeqCst) == 1 && self.refusals.load(Ordering::SeqCst) == 0;
            if !taken {
                let permit = self.lane.admit().await?;
                self.sends.fetch_add(1, Ordering::SeqCst);
                return Ok(permit);
            }
            let other_call = self.lane.admit().await.expect("the post is over");
            let refused = self.lane.admit().await;
            other_call
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .unwrap();
            assert!(matches!(refused, Err(AdmissionError::Blocked)));
            self.refusals.fetch_add(1, Ordering::SeqCst);
            refused
        })
    }
}

/// Another call has the send lane when the ticker deletes the old sticky.
#[tokio::test]
async fn the_old_sticky_goes_although_the_lane_is_busy_at_first() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    assert_eq!(world.discord.texts(), [STICKY, EVENT]);
    let lane = Arc::new(TakenAfterThePost {
        lane: world.lane.clone(),
        sends: AtomicUsize::new(0),
        refusals: AtomicUsize::new(0),
    });
    let origin = Some(world.mock.origin());
    let rest = ActionExecutor::with_admission(TOKEN.to_owned(), origin, lane.clone()).unwrap();
    let due = world.start + 61 * SECOND;
    tick(world.db.pool(), &rest, GUILD_S, || due).await.unwrap();
    assert_eq!(lane.refusals.load(Ordering::SeqCst), 1);
    assert_eq!(world.discord.texts(), [EVENT, STICKY]);
    assert_eq!(world.discord.sent(STICKY), 1);
    assert_eq!(world.discord.deleted(), [OLD]);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// #3657: Discord does not take the delete of the old sticky. The part of the bot that handles
/// gateway messages deletes it later, without a message and without another tick.
#[tokio::test]
async fn an_old_sticky_that_could_not_be_deleted_goes_later() {
    let world = world!(5);
    let guard = world.bot.dispatch_guard();
    world.bot.dispatch_remaining(&Event::Resumed);
    world.wait_for_the_first_read().await;
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.discord.0.lock().unwrap().limited_deletes = 1;
    world.tick(now).await;
    assert_eq!(world.discord.texts(), [STICKY, EVENT, STICKY]);
    let gone = async {
        while world.discord.deleted().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(7), gone).await;
    gone.expect("the old sticky goes");
    assert_eq!(world.discord.deleted(), [OLD]);
    world.assert_sticky_is_last().await;
    drop(guard);
    world.close().await;
}

/// #3657: the database refuses to save the new sticky. The new one goes, the old one stays,
/// and the next tick does not try again.
#[tokio::test]
async fn a_sticky_that_could_not_be_saved_goes_and_the_old_one_stays() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_save() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$;
         CREATE TRIGGER refuse_save BEFORE UPDATE OF last_message_id ON sticky_messages
           FOR EACH ROW EXECUTE FUNCTION refuse_save();",
    )
    .execute(world.db.pool())
    .await
    .unwrap();
    let ticked = tick(world.db.pool(), &world.rest, GUILD_S, || now).await;
    assert!(matches!(ticked, Err(ErrorClass::Database)), "{ticked:?}");
    world.tick(now + 15 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 1);
    assert_eq!(world.discord.texts(), [STICKY, EVENT]);
    assert_eq!(world.discord.live()[0].0, OLD);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    let refused = Some("scheduled_repost_refused".to_owned());
    let audits = world.sticky_audits().await;
    assert_eq!(audits, [("post_failed".to_owned(), refused)]);
    world.close().await;
}

/// The sticky's row changes while the ticker's claim waits for it.
#[tokio::test]
async fn a_sticky_that_moves_during_the_claim_stays() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    let mut held = world.hold_sticky(CHANNEL_S).await;
    let moved = async {
        world.wait_for_a_blocked_query().await;
        sqlx::query("UPDATE sticky_messages SET last_message_id = $1")
            .bind((OLD + 500).to_string())
            .execute(&mut *held)
            .await
            .unwrap();
        held.commit().await.unwrap();
    };
    tokio::join!(world.tick(world.start + 61 * SECOND), moved);
    assert_eq!(world.discord.sent(STICKY), 0);
    let saved = world.saved().await;
    assert_eq!(saved, (Some((OLD + 500).to_string()), false));
    world.close().await;
}

/// The control for the stale choices above: the stopped tick still does its work.
#[tokio::test]
async fn a_sticky_that_did_not_change_after_the_choice_moves() {
    let world = world!(1);
    world.tick_with_a_stale_choice(async {}).await;
    assert_eq!(world.discord.sent(STICKY), 1);
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// The database answers after the last moment for a post in this tick.
#[tokio::test]
async fn a_late_claim_posts_nothing_and_locks_nothing() {
    let world = world!(60);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    world.tick(now).await;
    let due = world.start + 61 * SECOND;
    let began = Instant::now() - Duration::from_secs(89);
    let held = world.hold_sticky(CHANNEL_S).await;
    let clock = || due;
    let late = crate::scheduled_sticky::repost_buried(
        world.db.pool(),
        &world.rest,
        GUILD_S,
        &clock,
        began,
    );
    let release = async {
        world.wait_for_a_blocked_query().await;
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        held.commit().await.unwrap();
    };
    tokio::join!(async { late.await.unwrap() }, release);
    assert_eq!(world.discord.sent(STICKY), 0);
    assert_eq!(world.saved().await, (Some(OLD.to_string()), false));
    world.tick(due).await;
    world.assert_sticky_is_last().await;
    world.close().await;
}

/// The IDs are text in the database, and an ID with more digits is newer.
#[tokio::test]
async fn message_ids_compare_as_numbers() {
    let world = world!(5);
    for (sticky, scheduled, buried) in [
        ("999", "1000", true),
        ("1000", "999", false),
        ("1000", "1000", false),
        ("1000", "1001", true),
        ("1000", "not an id", false),
    ] {
        world.schedule(world.start + 900 * SECOND, None).await;
        sqlx::query("UPDATE scheduled_messages SET last_message_id = $1, last_run_at = $2")
            .bind(scheduled)
            .bind(format_iso_ms(world.start))
            .execute(world.db.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE sticky_messages SET last_message_id = $1")
            .bind(sticky)
            .execute(world.db.pool())
            .await
            .unwrap();
        let found = store::buried_stickies(world.db.pool(), GUILD_S).await;
        assert_eq!(found.unwrap().len(), usize::from(buried), "{scheduled}");
    }
    world.close().await;
}

#[tokio::test]
async fn outage_recovery_after_the_scheduled_deadline_keeps_the_receipt() {
    let world = world!(5);
    let now = world.start + 10 * SECOND;
    world.schedule(now, None).await;
    let pool = world.db.pool();
    sqlx::raw_sql(
        "CREATE SEQUENCE unavailable;
         CREATE FUNCTION unavailable() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM nextval('unavailable'); RAISE EXCEPTION 'offline'; END $$;
         CREATE TRIGGER offline_save BEFORE UPDATE OF last_message_id ON sticky_messages
           FOR EACH ROW EXECUTE FUNCTION unavailable();
         CREATE TRIGGER offline_cleanup BEFORE INSERT ON sticky_old_messages
           FOR EACH ROW EXECUTE FUNCTION unavailable();",
    )
    .execute(pool)
    .await
    .unwrap();

    // Drop the tick just as the supervisor does, after both save attempts and settlement fail.
    let outage = async {
        while sqlx::query_scalar::<_, i64>("SELECT last_value FROM unavailable")
            .fetch_one(pool)
            .await
            .unwrap()
            < 3
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result = tick(pool, &world.rest, GUILD_S, || now) => panic!("early exit: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(10), outage) => result.unwrap(),
    }
    assert_eq!(world.discord.sent(STICKY), 1);
    assert_eq!(world.discord.live().len(), 3);
    sqlx::raw_sql(
        "DROP TRIGGER offline_save ON sticky_messages;
         DROP TRIGGER offline_cleanup ON sticky_old_messages;",
    )
    .execute(pool)
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while world.sticky_audits().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("receipt settled after the deadline");
    world.assert_sticky_is_last().await;
    world.tick(now + 15 * SECOND).await;
    assert_eq!(world.discord.sent(STICKY), 1);
    world.close().await;
}
