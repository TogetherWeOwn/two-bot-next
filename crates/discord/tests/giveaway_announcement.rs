//! Every giveaway winner is announced once, whatever fails on the way.
//!
//! The database and the send lane are real. Discord is a local double that
//! keeps each message it accepted and forgets a nonce after two minutes, the
//! shortest reading of Discord's "past few minutes". A restart or a second
//! worker is a real second process. Time passes by moving saved times back.

#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::process::{Child, Command};
use twilight_model::application::interaction::Interaction;
use two_bot_core::{
    giveaway_store::{self as store, NewDraw, NewGiveaway},
    send_admission::{PgSendAdmission, SendAdmission},
};
use two_bot_discord::{giveaway::GiveawayRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const STAFF: &str = "1550102030405060811";
const CARD: &str = "1550102030405060850";
const FIRST_MEMBER: u64 = 1_550_102_030_405_060_900;
/// More winners than one message holds.
const MANY: u64 = 100;
/// A placeholder, never a credential.
const TOKEN: &str = "giveaway-fixture-token";
/// The send lane frees itself this long after a request nobody finished.
const LANE_LEASE: i64 = 61;

/// What Discord does with one `POST`.
#[derive(Clone, Copy)]
enum Reply {
    Accept,
    /// Accept the message, then break the connection inside the answer.
    AcceptThenLose,
    /// Accept the message at once and answer this much later.
    AcceptThenWait(Duration),
    Refuse(u16),
}

struct Post {
    content: String,
    nonce: Value,
    at: OffsetDateTime,
}

struct Discord {
    posts: Vec<Post>,
    /// Scripted answers, then `Accept` for every later request.
    post_replies: VecDeque<Reply>,
    edit_replies: VecDeque<u16>,
    honours_nonce: bool,
}

impl Discord {
    fn answer(&mut self, request: &RestRequest) -> ScriptedResponse {
        let messages = format!("/api/v10/channels/{CHANNEL}/messages");
        if request.path.contains("/members/") {
            let user = request.path.rsplit('/').next().unwrap();
            return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
        }
        if request.method == "PATCH" && request.path == format!("{messages}/{CARD}") {
            return match self.edit_replies.pop_front() {
                Some(404) => ScriptedResponse::json(404, json!({"code": 10008})),
                Some(status) => ScriptedResponse::status(status),
                None => ScriptedResponse::json(200, json!({"id": CARD})),
            };
        }
        if request.method != "POST" || request.path != messages {
            return ScriptedResponse::json(200, json!({"id": "1"}));
        }
        let reply = self.post_replies.pop_front().unwrap_or(Reply::Accept);
        if let Reply::Refuse(status) = reply {
            return ScriptedResponse::status(status);
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let nobody = json!({"parse": [], "roles": [], "users": [], "replied_user": false});
        assert_eq!(body["allowed_mentions"], nobody);
        let receipt = ScriptedResponse::json(200, json!({"id": self.accept(&body).to_string()}));
        match reply {
            Reply::AcceptThenLose => receipt.truncated_body(),
            Reply::AcceptThenWait(time) => receipt.delayed(time),
            _ => receipt,
        }
    }

    /// The message id: the earlier one while its nonce is remembered.
    fn accept(&mut self, body: &Value) -> usize {
        let now = OffsetDateTime::now_utc();
        let known = self.posts.iter().position(|post| {
            self.honours_nonce
                && body["enforce_nonce"] == true
                && post.nonce == body["nonce"]
                && now - post.at < time::Duration::minutes(2)
        });
        if let Some(index) = known {
            return index + 1;
        }
        self.posts.push(Post {
            content: body["content"].as_str().unwrap().to_owned(),
            nonce: body["nonce"].clone(),
            at: now,
        });
        self.posts.len()
    }
}

struct World {
    db: TestDatabase,
    discord: Arc<Mutex<Discord>>,
    rest: MockRest,
}

impl World {
    async fn start() -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI needs a database"
            );
            eprintln!("skipped giveaway announcement: TWO_TEST_DATABASE_URL not set");
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("disposable test database");
        let discord = Arc::new(Mutex::new(Discord {
            posts: Vec::new(),
            post_replies: VecDeque::new(),
            edit_replies: VecDeque::new(),
            honours_nonce: true,
        }));
        let double = Arc::clone(&discord);
        let rest =
            MockRest::with_responder(move |request| double.lock().unwrap().answer(request)).await;
        Some(Self { db, discord, rest })
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    fn runtime(&self) -> GiveawayRuntime {
        runtime(self.pool().clone(), self.rest.origin(), true)
    }

    async fn tick(&self) -> bool {
        self.runtime().tick(GUILD).await.is_ok()
    }

    fn script_posts(&self, replies: impl IntoIterator<Item = Reply>) {
        self.discord.lock().unwrap().post_replies = replies.into_iter().collect();
    }

    /// Requests that change something, as `METHOD path`. The only reads are
    /// membership checks, never the messages of a channel.
    fn writes(&self) -> Vec<String> {
        let requests = self.rest.requests();
        let (reads, writes): (Vec<_>, Vec<_>) =
            requests.iter().partition(|request| request.method == "GET");
        assert!(reads.iter().all(|read| read.path.contains("/members/")));
        writes
            .iter()
            .map(|request| format!("{} {}", request.method, request.path))
            .collect()
    }

    fn posts(&self) -> usize {
        self.discord.lock().unwrap().posts.len()
    }

    fn contents(&self) -> Vec<String> {
        let discord = self.discord.lock().unwrap();
        discord
            .posts
            .iter()
            .map(|post| post.content.clone())
            .collect()
    }

    async fn wait_for_posts(&self, count: usize) {
        for _ in 0..1_000 {
            if self.posts() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} posts instead of {count}", self.posts());
    }

    /// What the runbook tells staff to do with a held giveaway.
    async fn release(&self, id: &str, posts_there: usize) {
        let released = sqlx::query(
            "UPDATE giveaways SET claim_token = 'announce:0:' || $1, claimed_at = NULL
              WHERE id = $2 AND status = 'drawn' AND announced_at IS NULL",
        )
        .bind(posts_there.to_string())
        .bind(id)
        .execute(self.pool())
        .await
        .unwrap();
        assert_eq!(released.rows_affected(), 1);
    }

    /// How often the channel names each of the first `winners` members.
    fn named(&self, winners: u64) -> Vec<usize> {
        let discord = self.discord.lock().unwrap();
        let count = |member: u64| {
            let mention = format!("<@{}>", FIRST_MEMBER + member);
            let naming = discord.posts.iter();
            naming
                .filter(|post| post.content.contains(&mention))
                .count()
        };
        (0..winners).map(count).collect()
    }

    async fn giveaway(&self, id: &str) {
        let now = OffsetDateTime::now_utc();
        let input = NewGiveaway {
            guild_id: GUILD.into(),
            id: id.into(),
            prize: "Test prize".into(),
            channel_id: CHANNEL.into(),
            message_id: CARD.into(),
            created_by: STAFF.into(),
            winners_count: 1,
            ends_at: now - time::Duration::seconds(1),
            requirements_json: json!({}),
            max_entries: 1_000,
            draw_nonce: two_bot_core::giveaway::mint_draw_nonce(),
            created_at: now,
        };
        store::create_giveaway(self.pool(), &input).await.unwrap();
        sqlx::query(
            "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, entered_at)
             VALUES ($1, $2, $3, now())",
        )
        .bind(GUILD)
        .bind(id)
        .bind(FIRST_MEMBER.to_string())
        .execute(self.pool())
        .await
        .unwrap();
    }

    /// A round that is drawn and saved, with its announcement still to come.
    async fn drawn(&self, id: &str, winners: u64) {
        self.giveaway(id).await;
        let now = OffsetDateTime::now_utc();
        let claimed = store::claim_specific(self.pool(), GUILD, id, now, now, "claim").await;
        let draw = round(&claimed.unwrap().unwrap(), 0, winners);
        store::commit_draw_from(self.pool(), &draw, "claim", now, "open")
            .await
            .unwrap()
            .unwrap();
    }

    async fn announced(&self, id: &str) -> bool {
        let row = store::get_giveaway(self.pool(), GUILD, id).await.unwrap();
        row.unwrap().announced_at.is_some()
    }

    /// Every saved giveaway and draw, to show that nothing touched them.
    async fn saved(&self) -> Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_array(
                (SELECT jsonb_agg(to_jsonb(g) ORDER BY g.id) FROM giveaways g),
                (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.giveaway_id, d.draw_no)
                   FROM giveaway_draws d))",
        )
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn draws(&self, id: &str) -> Vec<store::GiveawayDrawRow> {
        store::get_draws(self.pool(), GUILD, id).await.unwrap()
    }

    async fn pass(&self, seconds: i64) {
        for post in &mut self.discord.lock().unwrap().posts {
            post.at -= time::Duration::seconds(seconds);
        }
        for sql in [
            "UPDATE giveaways SET ends_at = ends_at - $1 * interval '1 second',
                    claimed_at = claimed_at - $1 * interval '1 second',
                    created_at = created_at - $1 * interval '1 second',
                    updated_at = updated_at - $1 * interval '1 second'",
            "UPDATE giveaway_draws SET drawn_at = drawn_at - $1 * interval '1 second'",
            "UPDATE discord_send_admission
                SET in_flight_since_ms = in_flight_since_ms - $1 * 1000,
                    hold_until_ms = GREATEST(hold_until_ms - $1 * 1000, 0)",
        ] {
            sqlx::query(sql)
                .bind(seconds)
                .execute(self.pool())
                .await
                .unwrap();
        }
    }

    /// Another bot process that runs one tick. `send_lane` off shows what the
    /// saved claim does alone.
    fn worker(&self, send_lane: bool) -> Child {
        let options = self.pool().connect_options();
        Command::new(std::env::current_exe().unwrap())
            .args(["worker_process", "--exact", "--nocapture"])
            .env("GIVEAWAY_WORKER_HOST", options.get_host())
            .env("GIVEAWAY_WORKER_PORT", options.get_port().to_string())
            .env("GIVEAWAY_WORKER_DATABASE", self.db.name())
            .env("GIVEAWAY_WORKER_DISCORD", self.rest.origin())
            .env("GIVEAWAY_WORKER_LANE", send_lane.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start a second bot process")
    }

    async fn close(self) {
        self.db.close().await.expect("drop the test database");
        self.rest.shutdown().await;
    }
}

fn runtime(pool: PgPool, discord: String, send_lane: bool) -> GiveawayRuntime {
    let executor = if send_lane {
        let lane = PgSendAdmission::new(pool.clone(), TOKEN).unwrap();
        ActionExecutor::with_admission(TOKEN.into(), Some(discord), Arc::new(lane))
    } else {
        ActionExecutor::with_proxy(TOKEN.into(), Some(discord))
    };
    GiveawayRuntime::new(pool, executor.unwrap())
}

/// The body of [`World::worker`]. It does nothing in an ordinary test run.
#[tokio::test]
async fn worker_process() {
    let Ok(discord) = std::env::var("GIVEAWAY_WORKER_DISCORD") else {
        return;
    };
    let setting = |name: &str| std::env::var(name).unwrap();
    let options = PgConnectOptions::new_without_pgpass()
        .host(&setting("GIVEAWAY_WORKER_HOST"))
        .port(setting("GIVEAWAY_WORKER_PORT").parse().unwrap())
        .username("agent_test")
        .password("")
        .database(&setting("GIVEAWAY_WORKER_DATABASE"))
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPool::connect_with(options).await.unwrap();
    let send_lane = setting("GIVEAWAY_WORKER_LANE") == "true";
    let _ = runtime(pool, discord, send_lane).tick(GUILD).await;
}

fn round(giveaway: &store::GiveawayRow, draw_no: i32, winners: u64) -> NewDraw {
    let seed = two_bot_core::giveaway::draw_seed(&giveaway.draw_nonce, i64::from(draw_no));
    let ids = (0..winners).map(|n| (FIRST_MEMBER + n).to_string());
    NewDraw {
        guild_id: GUILD.into(),
        giveaway_id: giveaway.id.clone(),
        draw_no,
        drawn_at: OffsetDateTime::now_utc(),
        eligible_count: winners as i32,
        eligible_hash: "0".repeat(64),
        seed: seed.unwrap(),
        winner_ids: json!(ids.collect::<Vec<_>>()),
        reroll_kind: (draw_no > 0).then(|| "full".into()),
    }
}

fn reroll(id: &str) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": "1550102030405060870", "token": "fixture", "type": 2, "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD,
        "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "32", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": STAFF, "username": "staff", "discriminator": "0"}},
        "data": {"id": "4444", "name": "giveaway", "type": 1, "options": [
            {"name": "reroll", "type": 1, "options": [{"name": "id", "type": 3, "value": id}]}]}
    }))
    .unwrap()
}

#[tokio::test]
async fn one_tick_draws_edits_the_card_and_posts_the_winner() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("one").await;
    assert!(world.tick().await);
    let messages = format!("/api/v10/channels/{CHANNEL}/messages");
    let expected = [
        format!("PATCH {messages}/{CARD}"),
        format!("POST {messages}"),
    ];
    assert_eq!(world.writes(), expected);
    assert_eq!(world.named(1), [1]);
    assert!(world.announced("one").await);
    let lane_taken: bool = sqlx::query_scalar("SELECT in_flight FROM discord_send_admission")
        .fetch_one(world.pool())
        .await
        .unwrap();
    assert!(!lane_taken, "other Discord calls must not have to wait");
    assert!(world.tick().await);
    assert_eq!(world.writes(), expected, "a finished giveaway stays quiet");
    world.close().await;
}

#[tokio::test]
async fn a_list_longer_than_one_message_names_every_winner_once() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("many", MANY).await;
    assert!(world.tick().await);
    assert!(world.posts() > 1);
    assert_eq!(world.named(MANY), [1; MANY as usize]);
    assert!(world.announced("many").await);
    world.close().await;
}

#[tokio::test]
async fn a_failed_card_edit_delays_the_winners_or_is_skipped() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("deleted", 1).await;
    world.discord.lock().unwrap().edit_replies = [404].into();
    assert!(world.tick().await, "a deleted card needs no edit");
    assert_eq!(world.posts(), 1);

    world.drawn("outage", 1).await;
    world.discord.lock().unwrap().edit_replies = [503].into();
    assert!(!world.tick().await);
    assert_eq!(world.posts(), 1, "no winners before their card");
    // Nothing was posted yet, so how long the outage lasts does not matter.
    world.pass(86_400).await;
    assert!(world.tick().await);
    assert_eq!(world.posts(), 2);
    assert!(world.announced("outage").await);
    world.close().await;
}

#[tokio::test]
async fn a_reroll_posts_only_its_own_round() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("again").await;
    assert!(world.tick().await);
    let first = world.draws("again").await;
    world.script_posts([Reply::Refuse(403)]);
    world.runtime().command(&reroll("again")).await;
    let both = world.draws("again").await;
    assert_eq!((both.len(), &both[0]), (2, &first[0]));
    assert!(!world.announced("again").await);
    assert!(world.tick().await);
    assert_eq!(world.draws("again").await, both, "a retry never draws");
    let posts = world.contents();
    assert_eq!(posts.len(), 2);
    assert!(posts[0].contains(&both[0].seed) && posts[1].contains(&both[1].seed));
    assert!(world.announced("again").await);
    world.close().await;
}

#[tokio::test]
async fn workers_in_separate_processes_never_send_the_same_post() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("raced", MANY).await;
    // Take away both other protections, so only the saved claim is left. The
    // slow answer keeps the first post open while the others arrive.
    world.discord.lock().unwrap().honours_nonce = false;
    world.script_posts([Reply::AcceptThenWait(Duration::from_secs(2))]);
    let mut workers: Vec<Child> = (0..6).map(|_| world.worker(false)).collect();
    for worker in &mut workers {
        assert!(worker.wait().await.unwrap().success());
    }
    assert_eq!(world.named(MANY), [1; MANY as usize]);
    assert!(world.announced("raced").await);
    assert_eq!(world.draws("raced").await.len(), 1);
    world.close().await;
}

#[tokio::test]
async fn a_reroll_while_another_process_posts_replaces_the_rest_of_the_old_round() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("crossed", MANY).await;
    world.script_posts([Reply::AcceptThenWait(Duration::from_secs(2))]);
    let mut other = world.worker(true);
    world.wait_for_posts(1).await;
    let row = store::get_giveaway(world.pool(), GUILD, "crossed").await;
    let next = round(&row.unwrap().unwrap(), 1, 1);
    store::insert_reroll_draw(world.pool(), &next)
        .await
        .unwrap();
    assert!(other.wait().await.unwrap().success());
    assert!(world.tick().await);
    let posts = world.contents();
    assert_eq!(posts.len(), 2);
    assert!(posts[1].contains(&next.seed));
    assert!(world.announced("crossed").await);
    world.close().await;
}

#[tokio::test]
async fn a_lost_answer_is_settled_while_discord_remembers_the_nonce() {
    for lost in [Reply::AcceptThenLose, Reply::Refuse(503)] {
        let Some(world) = World::start().await else {
            return;
        };
        world.drawn("lost", MANY).await;
        let draws = world.draws("lost").await;
        world.script_posts([Reply::Accept, lost]);
        assert!(!world.tick().await);
        assert!(!world.announced("lost").await);
        world.pass(LANE_LEASE).await;
        // The card is done already, so it cannot get in the way of the retry.
        world.discord.lock().unwrap().edit_replies = [503].into();
        assert!(world.tick().await);
        assert_eq!(world.named(MANY), [1; MANY as usize]);
        assert!(world.announced("lost").await);
        assert_eq!(world.draws("lost").await.len(), draws.len());
        world.close().await;
    }
}

#[tokio::test]
async fn an_answer_lost_for_longer_is_held_and_never_repeated() {
    for (lost, posted) in [(Reply::AcceptThenLose, 1), (Reply::Refuse(503), 0)] {
        let Some(world) = World::start().await else {
            return;
        };
        world.drawn("held", 1).await;
        world.script_posts([lost]);
        assert!(!world.tick().await);
        // A later refusal says nothing about the first, unanswered attempt.
        world.pass(LANE_LEASE).await;
        world.script_posts([Reply::Refuse(403)]);
        assert!(!world.tick().await);
        world.pass(120).await;
        let (saved, writes) = (world.saved().await, world.writes());
        assert!(!world.tick().await, "the job must show that it needs staff");
        assert_eq!(world.writes(), writes);
        assert_eq!(world.saved().await, saved);
        assert_eq!(world.posts(), posted);
        assert!(!world.announced("held").await);

        world.release("held", posted).await;
        assert!(world.tick().await);
        assert_eq!(world.named(1), [1]);
        assert!(world.announced("held").await);
        world.close().await;
    }
}

#[tokio::test]
async fn a_restart_between_two_posts_finishes_the_list() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("killed", MANY).await;
    let minute = Duration::from_secs(60);
    world.script_posts([Reply::Accept, Reply::AcceptThenWait(minute)]);
    let mut first = world.worker(true);
    // Discord has the second post and holds back its answer.
    world.wait_for_posts(2).await;
    first.kill().await.expect("SIGKILL");
    world.pass(LANE_LEASE).await;
    assert!(world.worker(true).wait().await.unwrap().success());
    assert_eq!(world.named(MANY), [1; MANY as usize]);
    assert!(world.announced("killed").await);
    world.close().await;
}

#[tokio::test]
async fn winners_wait_for_as_long_as_the_bot_may_not_post() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("denied", MANY).await;
    world.script_posts([Reply::Accept, Reply::Refuse(403), Reply::Refuse(403)]);
    assert!(!world.tick().await);
    world.pass(86_400).await;
    assert!(!world.tick().await);
    assert_eq!(world.posts(), 1);
    assert!(!world.announced("denied").await);
    world.pass(86_400).await;
    assert!(world.tick().await);
    assert_eq!(world.named(MANY), [1; MANY as usize]);
    assert!(world.announced("denied").await);
    world.close().await;
}

#[tokio::test]
async fn a_busy_send_lane_only_delays_the_winners() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("busy", 1).await;
    // Without a card, the winners post is what meets the busy lane.
    sqlx::query("UPDATE giveaways SET message_id = 'pending'")
        .execute(world.pool())
        .await
        .unwrap();
    let lane = PgSendAdmission::new(world.pool().clone(), TOKEN).unwrap();
    let _permit = lane.admit().await.unwrap();
    assert!(!world.tick().await);
    assert_eq!(world.posts(), 0);
    world.pass(86_400).await;
    assert!(world.tick().await);
    assert_eq!(world.named(1), [1]);
    assert!(world.announced("busy").await);
    world.close().await;
}

/// The version before this one never recorded what it had posted. It left a
/// drawn giveaway with neither a claim nor a receipt.
#[tokio::test]
async fn old_draws_without_a_receipt_stay_untouched_and_quiet() {
    let Some(world) = World::start().await else {
        return;
    };
    // More than one tick looks at, so they could also crowd out a new one.
    for old in 0..30 {
        world.drawn(&format!("old-{old:02}"), 1).await;
    }
    sqlx::query("UPDATE giveaways SET claim_token = NULL, claimed_at = NULL")
        .execute(world.pool())
        .await
        .unwrap();
    world.pass(3 * 86_400).await;
    let saved = world.saved().await;
    assert!(world.tick().await);
    assert_eq!(world.writes(), [""; 0]);
    assert_eq!(world.saved().await, saved);

    world.drawn("new", 1).await;
    world.script_posts([Reply::Refuse(403)]);
    assert!(!world.tick().await);
    assert!(world.tick().await);
    assert_eq!(world.posts(), 1);
    assert!(world.announced("new").await);

    world.release("old-07", 0).await;
    assert!(world.tick().await);
    assert!(world.tick().await);
    assert_eq!(world.posts(), 2);
    assert!(world.announced("old-07").await);
    assert!(!world.announced("old-08").await);
    world.close().await;
}
