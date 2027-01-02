//! The bot cannot delete the old copy of a sticky at once (#3657). The bot, its database and
//! its send lane are the real ones. Only Discord is a loopback double.

use super::sticky_lane_tests::{bot, database, due_again, lane};
use super::{message, slash, wait_for_timeout, ActivityOutcome, CommandRuntime};
use super::{CHANNEL, CHANNEL_S, GUILD, GUILD_S};
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use sqlx::PgPool;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twilight_model::{channel::Message, gateway::event::Event, id::Id};
use two_bot_core::send_admission::SendCooldown;
use two_bot_core::sticky::store;
use two_bot_testsupport::TestDatabase;

pub(super) const FIRST: u64 = 9_000_000_000_000_000_000;

#[derive(Default)]
struct State {
    last_id: u64,
    live: Vec<u64>,
    /// Answers to the next deletes. Without one, Discord deletes the message.
    answers: VecDeque<ScriptedResponse>,
    deletes: Vec<(u64, Instant)>,
}

pub(super) struct World {
    db: TestDatabase,
    pub(super) rest: MockRest,
    pub(super) bot: Arc<CommandRuntime>,
    state: Arc<Mutex<State>>,
}

fn answer(state: &mut State, request: &RestRequest) -> ScriptedResponse {
    if !request.path.contains("/channels/") {
        return ScriptedResponse::json(200, json!({"id": "1"}));
    }
    if request.method == "GET" {
        return ScriptedResponse::json(200, json!([]));
    }
    if request.method != "DELETE" {
        state.last_id += 1;
        state.live.push(state.last_id);
        return ScriptedResponse::json(200, json!({"id": state.last_id.to_string()}));
    }
    let id = request.path.rsplit('/').next().unwrap().parse().unwrap();
    state.deletes.push((id, Instant::now()));
    if let Some(answer) = state.answers.pop_front() {
        return answer;
    }
    state.live.retain(|live| *live != id);
    ScriptedResponse::status(204)
}

impl World {
    pub(super) async fn new(answers: impl IntoIterator<Item = ScriptedResponse>) -> Self {
        let db = database().await;
        sqlx::query("UPDATE sticky_messages SET last_message_id = $1")
            .bind(FIRST.to_string())
            .execute(db.pool())
            .await
            .unwrap();
        let state = Arc::new(Mutex::new(State {
            last_id: FIRST,
            live: vec![FIRST],
            answers: answers.into_iter().collect(),
            ..State::default()
        }));
        let shared = Arc::clone(&state);
        let rest = MockRest::with_responder(move |request| {
            let answer = answer(&mut shared.lock().unwrap(), request);
            match request.method.as_str() {
                "POST" => answer.delayed(Duration::from_millis(100)),
                _ => answer,
            }
        })
        .await;
        let bot = bot(db.pool(), &rest);
        Self {
            db,
            rest,
            bot,
            state,
        }
    }

    pub(super) fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    pub(super) async fn chat(&self) -> ActivityOutcome {
        due_again(self.pool()).await;
        self.bot.on_message(&self.next_message()).await
    }

    pub(super) fn next_message(&self) -> Message {
        let mut state = self.state.lock().unwrap();
        state.last_id += 1;
        let mut chat = message(1, CHANNEL, false, Some(GUILD));
        chat.id = Id::new(state.last_id);
        chat
    }

    pub(super) async fn repost(&self) -> u64 {
        assert_eq!(self.chat().await, ActivityOutcome::Reposted);
        *self.live().last().unwrap()
    }

    /// Discord has the bot's first post, and the bot does not have the answer yet.
    pub(super) async fn wait_for_a_post(&self) {
        wait_for_timeout(
            || self.live().len() >= 2,
            "first sticky POST",
            Duration::from_secs(10),
        )
        .await;
    }

    async fn remove(&self) {
        let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
        self.bot.on_interaction(&remove).await;
    }

    pub(super) fn live(&self) -> Vec<u64> {
        self.state.lock().unwrap().live.clone()
    }

    pub(super) fn deletes_of(&self, id: u64) -> Vec<Instant> {
        let state = self.state.lock().unwrap();
        let deletes = state.deletes.iter().filter(|delete| delete.0 == id);
        deletes.map(|delete| delete.1).collect()
    }

    /// Only `live` is in the channel, and the bot has nothing left to delete.
    pub(super) async fn wait_for(&self, live: &[u64]) {
        let done = || self.live() == live;
        wait_for_timeout(done, "the old copies to go", Duration::from_secs(20)).await;
        let end = Instant::now() + Duration::from_secs(5);
        while !self.kept().await.is_empty() {
            assert!(Instant::now() < end, "{:?}", self.kept().await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The last row of the audit log comes after that.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    /// What the bot still has to delete: the message, its state and the seconds until the
    /// next try.
    pub(super) async fn kept(&self) -> Vec<(u64, String, i32)> {
        let rows: Vec<(String, String, i32)> = sqlx::query_as(
            "SELECT message_id, state,
                    round(extract(epoch FROM next_attempt_at - clock_timestamp()))::int
               FROM sticky_old_messages ORDER BY message_id",
        )
        .fetch_all(self.pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(id, state, wait)| (id.parse().unwrap(), state, wait))
            .collect()
    }

    /// The clean-up rows of the audit log about `id`: outcome and cause.
    pub(super) async fn audit_of(&self, id: u64) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT outcome || replace(reason, $1, '') FROM automation_audit_log
              WHERE action = 'sticky.cleanup' AND target_key = $2 AND starts_with(reason, $1)
              ORDER BY created_at",
        )
        .bind(id.to_string())
        .bind(CHANNEL_S)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// What a process leaves behind that stopped right after it saved a new post.
    async fn save_without_a_delete(&self) {
        let (now, claim) = (FIRST as i64 / 1_000_000, "claim");
        let current = (FIRST + 1).to_string();
        store::claim_sticky_post(self.pool(), GUILD_S, CHANNEL_S, claim, now)
            .await
            .unwrap()
            .expect("the sticky is due");
        store::record_sticky_post(self.pool(), GUILD_S, CHANNEL_S, &current, now, claim)
            .await
            .unwrap();
    }

    /// Let `seconds` pass for the lane and the pending deletes, and have the bot look.
    pub(super) async fn pass(&self, seconds: i32) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE public.discord_send_admission SET
               in_flight_since_ms = in_flight_since_ms - {seconds}000,
               hold_until_ms = GREATEST(hold_until_ms - {seconds}000, 0);
             UPDATE sticky_old_messages SET
               next_attempt_at = next_attempt_at - interval '{seconds} seconds'"
        )))
        .execute(self.pool())
        .await
        .unwrap();
        self.bot.dispatch_remaining(&Event::Resumed);
    }

    pub(super) async fn end(self) {
        drop(self.bot.dispatch_guard());
        self.rest.shutdown().await;
        self.db
            .close()
            .await
            .expect("drop only the owned test database");
    }
}

pub(super) fn rate_limited(seconds: f64) -> ScriptedResponse {
    ScriptedResponse::rate_limited(seconds, &seconds.to_string())
}

#[tokio::test]
async fn an_old_copy_goes_without_more_chat_after_the_lane_was_busy() {
    let world = World::new([]).await;
    // The lane closes during the post, for longer than the first try waits.
    let closed = async {
        world.wait_for_a_post().await;
        let four_seconds = SendCooldown::FiniteMs(4_000);
        lane(world.pool()).extend(four_seconds).await.unwrap();
    };
    let (current, ()) = tokio::join!(world.repost(), closed);
    assert_eq!(world.live(), [FIRST, current]);
    assert_eq!(world.audit_of(FIRST).await, ["pending admission_blocked"]);
    assert!(world.deletes_of(FIRST).is_empty());

    world.wait_for(&[current]).await;
    assert_eq!(
        world.audit_of(FIRST).await,
        ["pending admission_blocked", "ok"]
    );
    assert_eq!(world.deletes_of(FIRST).len(), 1);
    world.end().await;
}

#[tokio::test]
async fn a_rate_limited_delete_is_tried_again_once_discord_allows_it() {
    let world = World::new([rate_limited(6.0)]).await;
    let current = world.repost().await;
    assert_eq!(world.live(), [FIRST, current]);
    assert_eq!(world.audit_of(FIRST).await, ["pending rate_limited"]);

    world.wait_for(&[current]).await;
    let deletes = world.deletes_of(FIRST);
    assert_eq!(deletes.len(), 2);
    assert!(deletes[1] - deletes[0] >= Duration::from_secs(6));
    assert_eq!(world.audit_of(FIRST).await, ["pending rate_limited", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn deletes_without_a_clear_answer_are_tried_again_ever_more_slowly() {
    let world = World::new([500, 502].map(ScriptedResponse::status)).await;
    let current = world.repost().await;
    for (tries, wait) in [(1, 60), (2, 120)] {
        let kept = world.kept().await;
        assert_eq!(world.deletes_of(FIRST).len(), tries);
        assert!((wait - 2..=wait).contains(&kept[0].2), "{kept:?}");
        world.pass(wait).await;
        let tried = || world.deletes_of(FIRST).len() > tries;
        wait_for_timeout(tried, "another try", Duration::from_secs(5)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    world.wait_for(&[current]).await;
    assert_eq!(world.audit_of(FIRST).await, ["pending unavailable", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn several_old_copies_go_and_the_current_sticky_stays() {
    let world = World::new([(); 3].map(|()| rate_limited(0.05))).await;
    for _ in 0..2 {
        world.repost().await;
    }
    let current = world.repost().await;
    assert_eq!(world.live().len(), 4);
    assert_eq!(world.kept().await.len(), 3);

    world.wait_for(&[current]).await;
    assert!(world.deletes_of(current).is_empty());
    world.end().await;
}

#[tokio::test]
async fn removing_the_sticky_keeps_its_old_copies_for_the_clean_up() {
    let world = World::new([(); 2].map(|()| rate_limited(0.05))).await;
    let last = world.repost().await;
    world.remove().await;
    assert_eq!(world.live(), [FIRST, last]);
    let sticky = store::get_sticky(world.pool(), GUILD_S, CHANNEL_S).await;
    assert_eq!(sticky.unwrap(), None);

    world.wait_for(&[]).await;
    for old in [FIRST, last] {
        assert_eq!(world.audit_of(old).await, ["pending rate_limited", "ok"]);
    }
    world.end().await;
}

#[tokio::test]
async fn a_new_process_goes_on_with_the_clean_up() {
    let mut world = World::new([rate_limited(0.05), ScriptedResponse::status(403)]).await;
    let second = world.repost().await;
    let current = world.repost().await;
    drop(world.bot.dispatch_guard());
    let states: Vec<_> = world.kept().await.into_iter().map(|row| row.1).collect();
    assert_eq!(states, ["pending", "refused"]);

    world.bot = bot(world.pool(), &world.rest);
    world.bot.dispatch_remaining(&Event::Resumed);
    world.wait_for(&[current]).await;
    assert_eq!(world.audit_of(second).await, ["rejected rejected", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn a_new_process_tries_a_refused_delete_again() {
    let mut world = World::new([ScriptedResponse::status(403)]).await;
    let current = world.repost().await;
    drop(world.bot.dispatch_guard());
    assert_eq!(world.kept().await[0].1, "refused");

    world.bot = bot(world.pool(), &world.rest);
    world.bot.dispatch_remaining(&Event::Resumed);
    world.wait_for(&[current]).await;
    assert_eq!(world.audit_of(FIRST).await, ["rejected rejected", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn a_stopped_bot_deletes_nothing_more() {
    let world = World::new([rate_limited(0.05)]).await;
    let current = world.repost().await;
    drop(world.bot.dispatch_guard());
    world.pass(10).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(world.live(), [FIRST, current]);
    assert_eq!(world.kept().await.len(), 1);
    world.end().await;
}

#[tokio::test]
async fn a_process_that_stopped_before_the_first_try_leaves_the_copy_to_the_next() {
    let world = World::new([rate_limited(0.05)]).await;
    world.save_without_a_delete().await;
    let kept = world.kept().await;
    assert_eq!((kept[0].0, kept[0].1.as_str()), (FIRST, "new"));

    world.pass(10).await;
    world.wait_for(&[]).await;
    assert_eq!(world.audit_of(FIRST).await, ["pending rate_limited", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn a_new_process_finds_a_save_that_arrived_after_its_start() {
    let world = World::new([]).await;
    world.bot.dispatch_remaining(&Event::Resumed);
    tokio::time::sleep(Duration::from_secs(1)).await;
    world.save_without_a_delete().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    world.wait_for(&[]).await;
    world.end().await;
}

#[tokio::test]
async fn a_refused_delete_waits_until_the_bot_can_delete_in_the_channel() {
    let world = World::new([ScriptedResponse::status(403)]).await;
    let second = world.repost().await;
    assert_eq!(world.audit_of(FIRST).await, ["rejected rejected"]);
    let next = store::next_cleanup(world.pool(), GUILD_S).await.unwrap();
    assert_eq!(next, None, "no try by itself");
    assert_eq!(world.live(), [FIRST, second]);

    let current = world.repost().await;
    world.wait_for(&[current]).await;
    assert_eq!(world.deletes_of(FIRST).len(), 2);
    assert_eq!(world.audit_of(FIRST).await, ["rejected rejected", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn an_old_copy_that_a_moderator_deleted_needs_no_clean_up() {
    let world = World::new([ScriptedResponse::status(404)]).await;
    world.repost().await;
    assert_eq!(world.kept().await, []);
    assert!(world.audit_of(FIRST).await.is_empty());
    world.end().await;
}

#[tokio::test]
async fn a_post_that_came_after_the_removal_is_cleaned_up() {
    let world = World::new([rate_limited(0.05)]).await;
    let removed = async {
        world.wait_for_a_post().await;
        store::delete_sticky(world.pool(), GUILD_S, CHANNEL_S)
            .await
            .unwrap();
    };
    let (outcome, ()) = tokio::join!(world.chat(), removed);
    assert_eq!(outcome, ActivityOutcome::Held);
    let late = FIRST + 2;
    assert_eq!(world.audit_of(late).await, ["pending rate_limited"]);

    world.wait_for(&[]).await;
    assert_eq!(world.audit_of(late).await, ["pending rate_limited", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn the_current_sticky_is_not_cleaned_up() {
    let world = World::new([]).await;
    sqlx::query(
        "INSERT INTO sticky_old_messages (guild_id, channel_id, message_id)
         SELECT guild_id, channel_id, last_message_id FROM sticky_messages",
    )
    .execute(world.pool())
    .await
    .unwrap();
    world.pass(10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(world.live(), [FIRST]);

    let current = world.repost().await;
    world.wait_for(&[current]).await;
    world.end().await;
}

#[tokio::test]
async fn outage_recovery_retries_refused_deletes_without_another_restart() {
    let mut world = World::new([ScriptedResponse::status(403)]).await;
    let current = world.repost().await;
    drop(world.bot.dispatch_guard());
    assert_eq!(world.kept().await[0].1, "refused");
    sqlx::raw_sql(
        "CREATE SEQUENCE starts;
         CREATE FUNCTION fail_first() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN
             IF nextval('starts') = 1 THEN RAISE EXCEPTION 'offline'; END IF;
             RETURN NEW;
           END $$;
         CREATE TRIGGER offline BEFORE UPDATE ON sticky_old_messages
           FOR EACH ROW EXECUTE FUNCTION fail_first();",
    )
    .execute(world.pool())
    .await
    .unwrap();
    world.bot = bot(world.pool(), &world.rest);
    world.bot.dispatch_remaining(&Event::Resumed);
    world.wait_for(&[current]).await;
    assert_eq!(world.audit_of(FIRST).await, ["rejected rejected", "ok"]);
    world.end().await;
}

#[tokio::test]
async fn rollback_exports_retry_changes_to_old_cleanup_rows() {
    use two_bot_core::sticky::CleanupFailure;
    use two_bot_cutover::rollback_delta::{export_delta, report};

    let db = database().await;
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO sticky_old_messages
            (guild_id, channel_id, message_id, created_at, updated_at)
         VALUES ($1, $2, '10', '2000-01-01', '2000-01-01'),
                ($1, $2, '11', '2000-01-01', '2000-01-01')",
    )
    .bind(GUILD_S)
    .bind(CHANNEL_S)
    .execute(pool)
    .await
    .unwrap();
    store::postpone_cleanup(pool, CHANNEL_S, "10", CleanupFailure::Unclear)
        .await
        .unwrap();
    let since = "2001-01-01T00:00:00Z";
    let delta = report(pool, since).await.unwrap();
    let cleanup = delta
        .tables
        .iter()
        .find(|t| t.table == "sticky_old_messages")
        .unwrap();
    assert_eq!(cleanup.count, Some(1));
    let mut rows = Vec::new();
    export_delta(pool, since, &mut |line| {
        let item: serde_json::Value = serde_json::from_str(&line).unwrap();
        if item["table"] == "sticky_old_messages" {
            rows.push(item);
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0]["row"];
    assert_eq!(row["message_id"], "10");
    assert_eq!(row["failures"], 1);
    assert_eq!(row["state"], "pending");
    db.close().await.unwrap();
}
