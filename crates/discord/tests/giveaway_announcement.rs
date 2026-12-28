//! Every giveaway winner is announced once, whatever fails on the way.
//!
//! The database and the send lane are real. Discord is a local double that
//! keeps each message it accepted and forgets a nonce after two minutes, the
//! shortest reading of Discord's "past few minutes". A restart or a second
//! worker is a real second process. Time passes by moving saved times back.
//! What staff do by hand is the SQL in `docs/runbook.md`, taken from there.

#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::{AssertSqlSafe, PgPool};
use time::OffsetDateTime;
use tokio::process::{Child, Command};
use twilight_model::application::interaction::Interaction;
use two_bot_core::{
    giveaway_store::{self as store, NewDraw, NewGiveaway},
    send_admission::{PgSendAdmission, SendAdmission},
};
use two_bot_cutover::retention::{request_user_deletion, run_retention, RetentionMode};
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
/// From here on the bot leaves an unfinished giveaway to staff.
const TOO_LATE: i64 = 72 * 3_600;
const RUNBOOK: &str = include_str!("../../../docs/runbook.md");

/// The statements of the runbook's section on winners posts, in its order.
#[derive(Clone, Copy)]
enum Staff {
    FindHeld,
    Release,
    Park,
    Restore,
}

impl Staff {
    fn sql(self) -> String {
        let heading = "### Winners posts that are retried or held";
        let (_, section) = RUNBOOK.split_once(heading).unwrap();
        let section = section.split("\n### ").next().unwrap();
        let block = section.split("```sql\n").nth(self as usize + 1);
        let sql = block.expect("the runbook has this statement");
        let sql = sql.split("```").next().unwrap();
        sql.trim().trim_end_matches(';').replace("<guild>", GUILD)
    }
}

/// The two ways to delete a member's data.
#[derive(Clone, Copy)]
enum Erasure {
    /// `/privacy delete`
    OnRequest,
    /// `erase-member`
    ByOperator,
}
use Erasure::{ByOperator, OnRequest};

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
    /// How long each membership check takes.
    member_delay: Duration,
}

impl Discord {
    fn answer(&mut self, request: &RestRequest) -> ScriptedResponse {
        let messages = format!("/api/v10/channels/{CHANNEL}/messages");
        if request.path.contains("/members/") {
            let user = request.path.rsplit('/').next().unwrap();
            return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}))
                .delayed(self.member_delay);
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
            member_delay: Duration::ZERO,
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

    /// Drive the draw until Discord receives its first membership check.
    async fn stop_at_lookup(&self, draw: impl std::future::Future<Output = ()>) {
        let before = self.rest.requests().len();
        self.discord.lock().unwrap().member_delay = Duration::from_secs(2);
        tokio::select! {
            _ = draw => panic!("draw finished before the lookup"),
            _ = async {
                while self.rest.requests().len() == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        self.discord.lock().unwrap().member_delay = Duration::ZERO;
        assert!(self.rest.requests()[before].path.contains("/members/"));
    }

    async fn erase_first_member(&self) {
        use two_bot_cutover::deletion_intake::{
            deletion_receipt_for_requester, request_member_deletion,
        };
        let member = FIRST_MEMBER.to_string();
        let ack = request_member_deletion(self.pool(), GUILD, &member, "1550102030405060888")
            .await
            .unwrap();
        let report = run_retention(self.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        assert_eq!(report.deletions_completed, 1);
        let receipt = deletion_receipt_for_requester(self.pool(), GUILD, &member, &ack.request_id)
            .await
            .unwrap();
        assert_eq!(receipt.user_id, member);
    }

    async fn erase_during_lookup(&self, draw: impl std::future::Future<Output = ()>) {
        let previous = self.draws("race").await.len();
        tokio::pin!(draw);
        self.stop_at_lookup(&mut draw).await;
        self.erase_first_member().await;
        assert_eq!(self.draws("race").await.len(), previous);
        assert!(!self
            .saved()
            .await
            .to_string()
            .contains(&FIRST_MEMBER.to_string()));
        draw.await;
    }

    /// Staff started ending the giveaway before its deadline. The bot stopped
    /// during the lookup, and the deadline passed before the deletion receipt.
    async fn interrupted_end_across_deadline(&self) -> OffsetDateTime {
        self.two_entrants("trial").await;
        self.stop_at_lookup(self.runtime().command(&staff_command("end", "trial")))
            .await;
        let clicked_at = OffsetDateTime::now_utc();
        self.run("UPDATE giveaways SET ends_at = clock_timestamp()".into())
            .await;
        self.erase_first_member().await;
        clicked_at
    }

    /// The row that the runbook shows staff for `id`, if it is held.
    async fn held(&self, id: &str) -> Option<Value> {
        let find = format!(
            "SELECT COALESCE(jsonb_agg(to_jsonb(held)), '[]') FROM ({}) held",
            Staff::FindHeld.sql()
        );
        let rows: Value = sqlx::query_scalar(AssertSqlSafe(find))
            .fetch_one(self.pool())
            .await
            .unwrap();
        let rows = rows.as_array().unwrap();
        rows.iter().find(|row| row["id"] == id).cloned()
    }

    /// The same columns for a giveaway that the runbook does not show.
    async fn not_held(&self, id: &str) -> Value {
        assert_eq!(self.held(id).await, None);
        sqlx::query_scalar(
            "SELECT jsonb_build_object('id', id, 'updated_at', updated_at, 'draw_no',
                        (SELECT max(draw_no) FROM giveaway_draws WHERE giveaway_id = g.id))
               FROM giveaways g WHERE id = $1",
        )
        .bind(id)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    /// Release what staff selected. Returns how many giveaways that changed.
    async fn release(&self, selected: &Value, posts_there: usize) -> u64 {
        let mut sql = Staff::Release.sql();
        sql = sql.replace("<posts there>", &posts_there.to_string());
        for column in ["id", "draw_no", "updated_at"] {
            let value = &selected[column];
            let value = value.as_str().map_or(value.to_string(), str::to_owned);
            sql = sql.replace(&format!("<{column}>"), &value);
        }
        self.run(sql).await
    }

    async fn run(&self, sql: String) -> u64 {
        let done = sqlx::raw_sql(AssertSqlSafe(sql)).execute(self.pool()).await;
        done.unwrap().rows_affected()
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

    async fn two_entrants(&self, id: &str) {
        self.giveaway(id).await;
        self.run(
            "UPDATE giveaways SET ends_at = now() + interval '1 hour', winners_count = 2".into(),
        )
        .await;
        self.runtime()
            .enter(&click(id, 1), &format!("gw:{id}"))
            .await;
        assert_eq!(store::entry_count(self.pool(), GUILD, id).await.unwrap(), 2);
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

    /// Leave `id` as the version before this one does when it stops before it
    /// records anything. It drew 30 seconds ago, and the first `posted`
    /// winners posts are in the channel without a nonce.
    async fn drawn_by_older_version(&self, id: &str, winners: u64, posted: usize) {
        self.drawn(id, winners).await;
        let there = self.posts();
        self.script_posts(
            (0..posted)
                .map(|_| Reply::Accept)
                .chain([Reply::Refuse(403)]),
        );
        self.tick().await;
        assert_eq!(self.posts(), there + posted);
        self.script_posts([]);
        for post in &mut self.discord.lock().unwrap().posts[there..] {
            post.nonce = Value::Null;
        }
        self.save(id, "NULL", "NULL").await;
        self.pass(30).await;
    }

    /// Overwrite what `id` saved about its announcement.
    async fn save(&self, id: &str, claim_token: &str, claimed_at: &str) {
        let changed = self
            .run(format!(
                "UPDATE giveaways SET claim_token = {claim_token}, claimed_at = {claimed_at},
                        announced_at = NULL WHERE id = '{id}'"
            ))
            .await;
        assert_eq!(changed, 1);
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

    /// Delete the data of a member who is named in a saved draw.
    async fn erase(&self, how: Erasure, member: u64) {
        use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
        let member = (FIRST_MEMBER + member).to_string();
        assert!(self.saved().await.to_string().contains(&member));
        match how {
            OnRequest => {
                request_user_deletion(self.pool(), GUILD, &member)
                    .await
                    .unwrap();
                let report = run_retention(self.pool(), RetentionMode::Execute).await;
                assert_eq!(report.unwrap().deletions_completed, 1);
            }
            ByOperator => {
                let execute = ErasureMode::Execute { actor: STAFF };
                erase_member(self.pool(), GUILD, &member, execute)
                    .await
                    .unwrap();
            }
        }
        assert!(!self.saved().await.to_string().contains(&member));
    }

    /// Run `work` until the bot sent its write number `count`. It stops there until
    /// it is awaited again. The check comes before every step, so the bot cannot act
    /// on the answer to that write.
    async fn run_until_write<F: Future>(&self, count: usize, mut work: Pin<&mut F>) {
        std::future::poll_fn(|context| {
            if self.writes().len() >= count {
                return Poll::Ready(());
            }
            let step = work.as_mut().poll(context);
            assert!(step.is_pending(), "finished before write {count}");
            Poll::Pending
        })
        .await;
        assert_eq!(self.writes().len(), count);
    }

    /// Wait until somebody waits for a lock on `table`.
    async fn wait_for_lock(&self, table: &str) {
        for _ in 0..200 {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                    AND relation = $1::regclass
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
            )
            .bind(table)
            .fetch_one(self.pool())
            .await
            .unwrap();
            if waits {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("nobody waits for {table}");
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

fn staff_command_with_id(name: &str, id: &str, interaction_id: u64) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": interaction_id.to_string(), "token": format!("fixture-{interaction_id}"),
        "type": 2, "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD,
        "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "32", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": STAFF, "username": "staff", "discriminator": "0"}},
        "data": {"id": "4444", "name": "giveaway", "type": 1, "options": [
            {"name": name, "type": 1, "options": [{"name": "id", "type": 3, "value": id}]}]}
    }))
    .unwrap()
}

fn staff_command(name: &str, id: &str) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": "1550102030405060870", "token": "fixture", "type": 2, "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD,
        "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "32", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": STAFF, "username": "staff", "discriminator": "0"}},
        "data": {"id": "4444", "name": "giveaway", "type": 1, "options": [
            {"name": name, "type": 1, "options": [{"name": "id", "type": 3, "value": id}]}]}
    }))
    .unwrap()
}

/// The entry button, clicked by a member at `at`.
fn click_at(id: &str, member: u64, at: OffsetDateTime, seq: u64) -> Interaction {
    let at_ms = (at.unix_timestamp_nanos() / 1_000_000) as u64;
    let interaction = ((at_ms - 1_420_070_400_000) << 22) | (seq & 0x3f_ffff);
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": interaction.to_string(), "token": format!("fixture-{seq}"), "type": 3, "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD,
        "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "0", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": (FIRST_MEMBER + member).to_string(), "username": "member",
                "discriminator": "0"}},
        "data": {"custom_id": format!("gw:{id}"), "component_type": 2}
    }))
    .unwrap()
}

/// The entry button, clicked by a member right now.
fn click(id: &str, member: u64) -> Interaction {
    click_at(id, member, OffsetDateTime::now_utc(), member)
}

/// Clicks take turns with each other, with commands and with draws, so the turn
/// of a click can come after the end.
#[tokio::test]
async fn a_click_before_the_end_counts_when_its_turn_comes_after_it() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("closing").await;
    let in_time = click("closing", 1);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let end = "UPDATE giveaways SET ends_at = clock_timestamp() WHERE id = 'closing'";
    assert_eq!(world.run(end.into()).await, 1);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let too_late = click("closing", 2);

    let runtime = world.runtime();
    runtime.enter(&in_time, "gw:closing").await;
    runtime.enter(&too_late, "gw:closing").await;
    let entries = store::list_entries(world.pool(), GUILD, "closing").await;
    let mut members: Vec<_> = entries.unwrap().into_iter().map(|e| e.user_id).collect();
    members.sort();
    let expected = [FIRST_MEMBER, FIRST_MEMBER + 1].map(|member| member.to_string());
    assert_eq!(members, expected);

    assert!(world.tick().await);
    assert_eq!(world.draws("closing").await[0].eligible_count, 2);
    world.close().await;
}

/// Delayed clicks still consume the durable per-minute entry budget at
/// processing time and keep processing time as `entered_at`.
#[tokio::test]
async fn delayed_clicks_keep_the_durable_entry_limit_across_restarts() {
    let Some(world) = World::start().await else {
        return;
    };
    let member = (FIRST_MEMBER + 1).to_string();
    let runtime = world.runtime();
    let before = OffsetDateTime::now_utc();
    for i in 0..10u64 {
        let id = format!("delayed-budget-{i}");
        world.giveaway(&id).await;
        let open =
            format!("UPDATE giveaways SET ends_at = now() + interval '1 hour' WHERE id = '{id}'");
        assert_eq!(world.run(open).await, 1);
        let delayed = OffsetDateTime::now_utc() - time::Duration::seconds(65);
        let button = click_at(&id, 1, delayed, i + 1);
        runtime.enter(&button, &format!("gw:{id}")).await;
        store::cancel_audited(world.pool(), GUILD, &id, STAFF)
            .await
            .unwrap()
            .unwrap();
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(GUILD)
    .bind(&member)
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert_eq!(count, 10);
    let earliest: OffsetDateTime = sqlx::query_scalar(
        "SELECT MIN(entered_at) FROM giveaway_entries WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(GUILD)
    .bind(&member)
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert!(
        earliest >= before - time::Duration::seconds(30),
        "entered_at must record processing time, got {earliest} (before {before})"
    );

    drop(runtime);
    let restarted = world.runtime();
    for (seq, id, at) in [
        (11u64, "delayed-budget-10", OffsetDateTime::now_utc()),
        (
            12u64,
            "delayed-budget-11",
            OffsetDateTime::now_utc() - time::Duration::seconds(65),
        ),
    ] {
        world.giveaway(id).await;
        let open =
            format!("UPDATE giveaways SET ends_at = now() + interval '1 hour' WHERE id = '{id}'");
        assert_eq!(world.run(open).await, 1);
        restarted
            .enter(&click_at(id, 1, at, seq), &format!("gw:{id}"))
            .await;
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(GUILD)
        .bind(&member)
        .fetch_one(world.pool())
        .await
        .unwrap();
        assert_eq!(total, 10, "{id} must not exceed the durable limit");
        let requests = world.rest.requests();
        let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
        assert!(reply.contains("rate limit reached"), "{id}: {reply}");
    }
    world.close().await;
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

/// A draw checks up to 1000 entrants one by one, so a deletion can finish meanwhile.
#[tokio::test]
async fn an_entrant_whose_data_is_deleted_during_the_draw_does_not_win() {
    let Some(world) = World::start().await else {
        return;
    };
    let leaver = FIRST_MEMBER.to_string();
    for (id, by_staff) in [("tick", false), ("end", true)] {
        world.giveaway(id).await;
        world.discord.lock().unwrap().member_delay = Duration::from_secs(3);
        let before = world.rest.requests().len();
        let draw = async {
            if by_staff {
                let end = staff_command("end", id);
                world.runtime().command(&end).await;
            } else {
                world.tick().await;
            }
        };
        let deletion = async {
            while world.rest.requests().len() == before {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            request_user_deletion(world.pool(), GUILD, &leaver)
                .await
                .unwrap();
            run_retention(world.pool(), RetentionMode::Execute)
                .await
                .unwrap()
        };
        let ((), report) = tokio::join!(draw, deletion);
        assert_eq!(report.deletions_completed, 1);
        if by_staff {
            let requests = world.rest.requests();
            let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
            assert!(
                reply.contains("Giveaway was not drawn; try again."),
                "{reply}"
            );
        }

        assert!(world.tick().await);
        assert_eq!(world.named(1), [0], "{id}");
        assert!(!world.saved().await.to_string().contains(&leaver), "{id}");
        assert!(world.announced(id).await);
    }
    world.close().await;
}

#[tokio::test]
async fn erasure_does_not_reopen_an_interrupted_end() {
    for (state, erase) in [
        ("open", false),
        ("past", true),
        ("open", true),
        ("paused", true),
    ] {
        let Some(world) = World::start().await else {
            return;
        };
        world.two_entrants("trial").await;
        let runtime = world.runtime();
        if state == "paused" {
            runtime.command(&staff_command("pause", "trial")).await;
            let row = store::get_giveaway(world.pool(), GUILD, "trial")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "paused");
        } else if state == "past" {
            world.pass(3_601).await;
        }

        let end = staff_command("end", "trial");
        world.stop_at_lookup(runtime.command(&end)).await;
        assert!(world.draws("trial").await.is_empty());
        if erase {
            world.erase_first_member().await;
        }
        runtime.enter(&click("trial", 2), "gw:trial").await;
        let entries = store::entry_count(world.pool(), GUILD, "trial")
            .await
            .unwrap();
        assert!(world.tick().await);
        assert_eq!(
            (entries, world.posts()),
            if erase { (1, 1) } else { (2, 0) },
            "{state}"
        );
        world.pass(601).await;
        assert!(world.tick().await);
        assert_eq!(world.posts(), 1);
        let draws = world.draws("trial").await;
        assert_eq!(draws.len(), 1);
        assert!(world.announced("trial").await);
        if erase {
            assert_eq!(draws[0].winner_ids, json!([(FIRST_MEMBER + 1).to_string()]));
            assert_eq!(world.named(3), [0, 1, 0]);
        } else {
            assert_eq!(world.named(3), [1, 1, 0]);
        }
        world.close().await;
    }
}

#[tokio::test]
async fn queued_clicks_cannot_enter_after_an_interrupted_end() {
    let Some(world) = World::start().await else {
        return;
    };
    let clicked_at = world.interrupted_end_across_deadline().await;
    for member in [0, 2] {
        let button = click_at("trial", member, clicked_at, member);
        world.runtime().enter(&button, "gw:trial").await;
    }
    assert_eq!(
        store::entry_count(world.pool(), GUILD, "trial")
            .await
            .unwrap(),
        1
    );
    assert!(world.tick().await);
    assert_eq!(world.named(3), [0, 1, 0]);
    world.close().await;
}

#[tokio::test]
async fn pause_cannot_prevent_recovery_of_an_interrupted_end() {
    let Some(world) = World::start().await else {
        return;
    };
    world.interrupted_end_across_deadline().await;
    world
        .runtime()
        .command(&staff_command("pause", "trial"))
        .await;
    assert!(world.tick().await);
    assert_eq!(world.named(2), [0, 1]);
    world.close().await;
}

#[tokio::test]
async fn erasure_during_a_reroll_keeps_the_member_out_of_the_new_round() {
    for reroll in [false, true] {
        let Some(world) = World::start().await else {
            return;
        };
        world.two_entrants("race").await;
        let runtime = world.runtime();
        world.pass(3_601).await;
        if reroll {
            assert!(world.tick().await);
            assert_eq!(world.named(2), [1, 1]);
        }
        let old_posts = world.posts();
        world
            .erase_during_lookup(async {
                if reroll {
                    runtime.command(&staff_command("reroll", "race")).await;
                } else {
                    assert!(world.tick().await);
                }
            })
            .await;
        assert!(world.tick().await);
        let draws = world.draws("race").await;
        assert_eq!(draws.len(), usize::from(reroll) + 1);
        assert_eq!(world.posts(), old_posts + 1);
        let latest = draws.last().unwrap();
        let erased = FIRST_MEMBER.to_string();
        let post = &world.contents()[old_posts];
        let leaked = (
            latest.winner_ids.to_string().contains(&erased),
            post.contains(&erased),
        );
        assert_eq!(leaked, (false, false), "reroll={reroll} saved and posted");
        assert_eq!(latest.winner_ids, json!([(FIRST_MEMBER + 1).to_string()]));
        assert!(post.contains(&format!("<@{}>", FIRST_MEMBER + 1)));
        world.close().await;
    }
}

fn single_reroll(member: u64, interaction_id: u64) -> Interaction {
    let mut command =
        serde_json::to_value(staff_command_with_id("reroll", "race", interaction_id)).unwrap();
    command["data"]["options"][0]["options"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "user", "type": 6, "value": (FIRST_MEMBER + member).to_string()}));
    serde_json::from_value(command).unwrap()
}

#[tokio::test]
async fn single_reroll_can_retry_after_another_winner_is_erased() {
    let Some(world) = World::start().await else {
        return;
    };
    world.two_entrants("race").await;
    let runtime = world.runtime();
    runtime.enter(&click("race", 2), "gw:race").await;
    world.pass(3_601).await;
    assert!(world.tick().await);
    let named = world.named(3);
    let mut winners = (0..3).filter(|&i| named[i] == 1);
    let erased = winners.next().unwrap() as u64;
    let target = winners.next().unwrap() as u64;
    let command = single_reroll(target, 1550102030405060870);
    let mut reroll = Box::pin(runtime.command(&command));
    world.stop_at_lookup(&mut reroll).await;
    world.erase(OnRequest, erased).await;
    reroll.await;
    assert_eq!(world.draws("race").await.len(), 1);
    assert_eq!(world.posts(), 1);

    runtime
        .command(&single_reroll(target, 1550102030405060871))
        .await;
    assert_eq!(world.draws("race").await.len(), 2);
    assert_eq!(world.posts(), 2);
    assert_eq!(world.named(3), [1, 1, 1]);
    world.close().await;
}

#[tokio::test]
async fn erasure_during_a_single_reroll_does_not_restore_the_replaced_member() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("race").await;
    assert!(world.tick().await);
    assert_eq!(world.named(1), [1]);
    let command = single_reroll(0, 1550102030405060870);
    world
        .erase_during_lookup(world.runtime().command(&command))
        .await;
    let draws = world.draws("race").await;
    assert_eq!(
        draws.len(),
        1,
        "a reroll would save the erased id in reroll_kind"
    );
    assert_eq!(
        draws[0].winner_ids,
        json!(["0".repeat(FIRST_MEMBER.to_string().len())])
    );
    assert_eq!(draws[0].reroll_kind, None);
    let requests = world.rest.requests();
    let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(reply.contains("try again"), "{reply}");
    assert!(world.tick().await);
    assert_eq!(world.posts(), 1);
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
    world
        .runtime()
        .command(&staff_command("reroll", "again"))
        .await;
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
async fn a_winner_who_deletes_their_data_costs_no_other_winner_their_prize() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("owed", 3).await;
    world.script_posts([Reply::Refuse(403)]);
    assert!(!world.tick().await);
    assert_eq!(world.named(3), [0, 0, 0]);

    // The second winner uses `/privacy delete` before Discord takes the post.
    world.erase(OnRequest, 1).await;
    world.pass(60).await;
    assert!(world.tick().await);
    assert_eq!(world.named(3), [1, 0, 1]);
    assert!(world.announced("owed").await);
    world.close().await;
}

/// The bot has read the draw and edits the card when the winner's data goes.
#[tokio::test]
async fn a_winner_erased_before_the_claim_is_not_named() {
    for how in [OnRequest, ByOperator] {
        let Some(world) = World::start().await else {
            return;
        };
        let runtime = world.runtime();
        world.drawn("raced", 3).await;
        let mut tick = Box::pin(runtime.tick(GUILD));
        world.run_until_write(1, tick.as_mut()).await;
        world.erase(how, 1).await;
        assert!(tick.await.is_ok());
        assert_eq!(world.named(4), [1, 0, 1, 0]);
        assert!(world.announced("raced").await);

        // The same in a reroll, which draws members 0, 2 and 3.
        world
            .run(format!(
                "UPDATE giveaways SET winners_count = 3;
                 INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, entered_at)
                 SELECT '{GUILD}', 'raced', ({FIRST_MEMBER} + n)::text, now() FROM (VALUES (2), (3)) m(n)"
            ))
            .await;
        let reroll = staff_command("reroll", "raced");
        let mut reroll = Box::pin(runtime.command(&reroll));
        world.run_until_write(3, reroll.as_mut()).await;
        world.erase(how, 3).await;
        reroll.await;
        assert_eq!(world.draws("raced").await.len(), 2);
        assert_eq!(world.named(4), [2, 0, 2, 0]);
        assert!(world.announced("raced").await);
        world.close().await;
    }
}

/// The bot reaches the claim while the erasure has not finished.
#[tokio::test]
async fn a_claim_waits_for_an_erasure_that_is_still_running() {
    let Some(world) = World::start().await else {
        return;
    };
    let runtime = world.runtime();
    world.drawn("raced", 3).await;
    let mut tick = Box::pin(runtime.tick(GUILD));
    world.run_until_write(1, tick.as_mut()).await;
    // The erasure locks its tables by name, so it has `giveaways` when it stops here.
    let mut held = world.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE voice_rooms IN ROW EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let ((), ticked) = tokio::join!(world.erase(ByOperator, 1), async {
        world.wait_for_lock("voice_rooms").await;
        let release = async {
            world.wait_for_lock("giveaways").await;
            held.commit().await.unwrap();
        };
        tokio::join!(tick, release).0
    });
    assert!(ticked.is_ok());
    assert_eq!(world.named(3), [1, 0, 1]);
    world.close().await;
}

/// The first of two posts is on its way when a winner is erased. Everybody else is
/// named once, also after a retry with the same nonce. `named` is how often the
/// channel names the erased winner, in a post that Discord took before the erasure.
#[tokio::test]
async fn an_erasure_between_two_posts_moves_no_other_winner() {
    for (how, reply, member, named) in [
        (OnRequest, Reply::Accept, 10, 1),
        (ByOperator, Reply::AcceptThenLose, 10, 1),
        (OnRequest, Reply::Refuse(503), 10, 0),
        (ByOperator, Reply::Accept, MANY - 1, 0),
        (OnRequest, Reply::AcceptThenLose, MANY - 1, 0),
    ] {
        let Some(world) = World::start().await else {
            return;
        };
        let runtime = world.runtime();
        world.drawn("many", MANY).await;
        world.script_posts([reply]);
        let mut tick = Box::pin(runtime.tick(GUILD));
        world.run_until_write(2, tick.as_mut()).await;
        world.erase(how, member).await;
        if tick.await.is_err() {
            assert!(!world.announced("many").await);
            world.pass(LANE_LEASE).await;
            assert!(world.tick().await);
        }
        let mut expected = [1; MANY as usize];
        expected[member as usize] = named;
        assert_eq!(world.named(MANY), expected);
        assert_eq!(world.posts(), 2);
        assert!(world.announced("many").await);
        world.close().await;
    }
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

/// One staff member presses twice, or two of them reroll at the same time.
#[tokio::test]
async fn a_reroll_sent_before_the_new_winners_were_announced_leaves_them_alone() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("twice").await;
    assert!(world.tick().await);
    let runtime = world.runtime();
    let reroll = staff_command("reroll", "twice");
    tokio::join!(runtime.command(&reroll), runtime.command(&reroll));
    assert_eq!(world.draws("twice").await.len(), 2);
    assert_eq!(world.posts(), 2, "the first winners and one reroll");
    let requests = world.rest.requests();
    let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(reply.contains("Giveaway not rerolled"), "{reply}");

    // Now they know the new winners, so another reroll is what they want.
    runtime.command(&reroll).await;
    assert_eq!(world.draws("twice").await.len(), 3);
    assert_eq!(world.posts(), 3);
    world.close().await;
}

/// Discord accepts the first reroll post, then the completion update fails once
/// so `announced_at` stays NULL. The queued reroll must preserve that reroll.
#[tokio::test]
async fn a_queued_reroll_preserves_the_first_reroll_when_recording_announcement_fails() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("reroll-announce-fail").await;
    for offset in 1..8u64 {
        sqlx::query(
            "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, entered_at)
             VALUES ($1, $2, $3, now())",
        )
        .bind(GUILD)
        .bind("reroll-announce-fail")
        .bind((FIRST_MEMBER + offset).to_string())
        .execute(world.pool())
        .await
        .unwrap();
    }
    assert!(world.tick().await);
    assert_eq!(world.draws("reroll-announce-fail").await.len(), 1);
    assert_eq!(world.posts(), 1);

    for sql in [
        "CREATE SEQUENCE fail_announce_once",
        "CREATE FUNCTION fail_announce_once_fn() RETURNS trigger AS $$
         BEGIN
             IF nextval('fail_announce_once') = 1 THEN
                 RAISE EXCEPTION 'injected announcement completion failure';
             END IF;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql",
        "CREATE TRIGGER fail_announce_once_trg
         BEFORE UPDATE ON giveaways
         FOR EACH ROW
         WHEN (OLD.announced_at IS NULL AND NEW.announced_at IS NOT NULL)
         EXECUTE FUNCTION fail_announce_once_fn()",
    ] {
        world.run(sql.into()).await;
    }

    let runtime = world.runtime();
    let first = staff_command_with_id("reroll", "reroll-announce-fail", 1_550_102_030_405_060_871);
    let second = staff_command_with_id("reroll", "reroll-announce-fail", 1_550_102_030_405_060_872);
    let before_replies = world.rest.requests().len();
    tokio::join!(runtime.command(&first), runtime.command(&second));

    assert_eq!(world.draws("reroll-announce-fail").await.len(), 2);
    assert_eq!(world.posts(), 2);
    assert!(!world.announced("reroll-announce-fail").await);
    let replies: Vec<String> = world.rest.requests()[before_replies..]
        .iter()
        .filter(|request| request.method == "PATCH" && request.path.contains("/webhooks/"))
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect();
    assert!(
        replies
            .iter()
            .any(|reply| reply.contains("its announcement will retry shortly")),
        "{replies:?}"
    );
    assert!(
        replies
            .iter()
            .any(|reply| reply.contains("Giveaway not rerolled")),
        "{replies:?}"
    );

    world.pass(11).await;
    assert!(world.tick().await);
    assert!(world.announced("reroll-announce-fail").await);
    assert_eq!(world.draws("reroll-announce-fail").await.len(), 2);
    assert_eq!(world.posts(), 2);

    let third = staff_command_with_id("reroll", "reroll-announce-fail", 1_550_102_030_405_060_873);
    runtime.command(&third).await;
    assert_eq!(world.draws("reroll-announce-fail").await.len(), 3);
    assert_eq!(world.posts(), 3);
    assert!(world.announced("reroll-announce-fail").await);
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

        let held = world.held("held").await.unwrap();
        assert_eq!(world.release(&held, posted).await, 1);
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

/// The restart comes while `/giveaway end` checks the members, days before the
/// deadline or during a pause. Entries are closed from then on.
#[tokio::test]
async fn a_restart_during_giveaway_end_only_delays_the_winners() {
    let Some(world) = World::start().await else {
        return;
    };
    for status in ["open", "paused"] {
        world.giveaway(status).await;
        let early = format!(
            "UPDATE giveaways SET ends_at = now() + interval '3 days', status = '{status}'
              WHERE id = '{status}'"
        );
        assert_eq!(world.run(early).await, 1);
        let now = OffsetDateTime::now_utc();
        let claimed = store::claim_specific(world.pool(), GUILD, status, now, now, "end").await;
        claimed.unwrap().unwrap();
    }
    assert!(world.tick().await);
    assert_eq!(world.posts(), 0, "the command may still be running");

    world.pass(601).await;
    assert!(world.tick().await);
    assert_eq!(world.named(1), [2]);
    for id in ["open", "paused"] {
        assert_eq!(world.draws(id).await.len(), 1);
        assert!(world.announced(id).await);
    }
    world.close().await;
}

/// A paused giveaway carrying a draw claim must refuse `/giveaway resume` so
/// it cannot reopen days early and still be drawn by the next tick.
#[tokio::test]
async fn a_claimed_paused_giveaway_cannot_resume_and_instead_finishes_its_draw() {
    let Some(world) = World::start().await else {
        return;
    };
    let runtime = world.runtime();
    world.giveaway("paused-claim").await;
    world
        .run(
            "UPDATE giveaways SET ends_at = now() + interval '6 days' WHERE id = 'paused-claim'"
                .into(),
        )
        .await;
    runtime
        .command(&staff_command("pause", "paused-claim"))
        .await;
    let paused = store::get_giveaway(world.pool(), GUILD, "paused-claim")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, "paused");
    let now = OffsetDateTime::now_utc();
    store::claim_specific(world.pool(), GUILD, "paused-claim", now, now, "end")
        .await
        .unwrap()
        .unwrap();
    world.pass(601).await;

    runtime
        .command(&staff_command("resume", "paused-claim"))
        .await;
    let requests = world.rest.requests();
    let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(reply.contains("mid-draw"), "{reply}");
    let still_claimed = store::get_giveaway(world.pool(), GUILD, "paused-claim")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_claimed.status, "paused");
    assert!(still_claimed.claim_token.is_some());
    let resume_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM automation_audit_log
          WHERE guild_id = $1 AND action = 'giveaway.resume' AND target_key = 'paused-claim'",
    )
    .bind(GUILD)
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert_eq!(resume_audits, 0);

    assert!(world.tick().await);
    assert_eq!(world.draws("paused-claim").await.len(), 1);
    assert_eq!(world.posts(), 1);
    assert!(world.announced("paused-claim").await);

    // Control: once a transient claim is released, resume reopens normally.
    world.giveaway("paused-free").await;
    world
        .run(
            "UPDATE giveaways SET ends_at = now() + interval '6 days' WHERE id = 'paused-free'"
                .into(),
        )
        .await;
    runtime
        .command(&staff_command("pause", "paused-free"))
        .await;
    let now = OffsetDateTime::now_utc();
    store::claim_specific(world.pool(), GUILD, "paused-free", now, now, "transient")
        .await
        .unwrap()
        .unwrap();
    assert!(
        store::release_claim(world.pool(), GUILD, "paused-free", "transient", now)
            .await
            .unwrap()
    );
    runtime
        .command(&staff_command("resume", "paused-free"))
        .await;
    let requests = world.rest.requests();
    let reply = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(reply.contains("Giveaway resumed."), "{reply}");
    let reopened = store::get_giveaway(world.pool(), GUILD, "paused-free")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened.status, "open");
    assert!(reopened.claim_token.is_none());
    assert!(world.tick().await);
    assert!(world.tick().await);
    assert!(world.draws("paused-free").await.is_empty());
    assert_eq!(world.posts(), 1);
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

#[tokio::test]
async fn giveaways_that_ended_long_ago_are_not_announced_at_once() {
    let Some(world) = World::start().await else {
        return;
    };
    for old in 0..10 {
        world.giveaway(&format!("overdue-{old}")).await;
    }
    world.pass(60 * 86_400).await;
    let saved = world.saved().await;
    let quiet = world.tick().await;
    assert_eq!(world.posts(), 0);
    assert!(!quiet, "the job must show that it needs staff");
    for _restart in 0..2 {
        assert!(world.worker(true).wait().await.unwrap().success());
    }
    assert_eq!(world.writes(), [""; 0]);
    assert_eq!(world.saved().await, saved);

    world.giveaway("new").await;
    world.tick().await;
    assert!(world.announced("new").await, "old ones hold up nothing");
    assert_eq!(world.posts(), 1);

    let cancel = staff_command("cancel", "overdue-0");
    world.runtime().command(&cancel).await;
    world.pass(LANE_LEASE).await;
    for old in 1..10 {
        let id = format!("overdue-{old}");
        world.runtime().command(&staff_command("end", &id)).await;
        assert_eq!(world.posts(), 1 + old, "only the one that staff chose");
        assert!(world.announced(&id).await);
    }
    assert!(world.tick().await, "staff settled all of them");
    assert_eq!(world.posts(), 10);
    world.close().await;
}

#[tokio::test]
async fn unfinished_giveaways_wait_for_staff_after_72_hours() {
    for already_drawn in [false, true] {
        for (late, posts) in [(TOO_LATE - 60, 1), (TOO_LATE, 0)] {
            let Some(world) = World::start().await else {
                return;
            };
            if already_drawn {
                world.drawn("late", 1).await;
            } else {
                world.giveaway("late").await;
            }
            world.pass(late).await;
            assert_eq!(world.tick().await, posts == 1);
            assert_eq!(world.posts(), posts, "{already_drawn}, {late} s late");
            assert_eq!(world.announced("late").await, posts == 1);
            world.close().await;
        }
    }
}

/// For example, Discord refused them and then the bot was off for weeks.
#[tokio::test]
async fn winners_drawn_long_ago_wait_until_staff_release_them() {
    let Some(world) = World::start().await else {
        return;
    };
    for old in 0..10 {
        world.drawn(&format!("owed-{old}"), 1).await;
    }
    world.pass(60 * 86_400).await;
    let saved = world.saved().await;
    let quiet = world.tick().await;
    assert_eq!(world.posts(), 0);
    assert!(!quiet, "the job must show that it needs staff");
    assert_eq!(world.writes(), [""; 0]);
    assert_eq!(world.saved().await, saved);

    let owed = world.held("owed-7").await.unwrap();
    assert_eq!(world.release(&owed, 0).await, 1);
    world.tick().await;
    assert_eq!(world.posts(), 1);
    assert!(world.announced("owed-7").await);
    world.close().await;
}

#[tokio::test]
async fn a_short_outage_only_delays_the_winners() {
    let Some(world) = World::start().await else {
        return;
    };
    world.giveaway("outage").await;
    world.pass(8 * 3_600).await;
    world.script_posts([Reply::AcceptThenWait(Duration::from_secs(60))]);
    let mut first = world.worker(true);
    world.wait_for_posts(1).await;
    first.kill().await.expect("SIGKILL");
    for _restart in 0..2 {
        world.pass(LANE_LEASE).await;
        assert!(world.worker(true).wait().await.unwrap().success());
    }
    assert_eq!(world.named(1), [1]);
    assert!(world.announced("outage").await);
    assert_eq!(world.draws("outage").await.len(), 1);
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

    let old = world.held("old-07").await.unwrap();
    assert_eq!(world.release(&old, 0).await, 1);
    assert!(world.tick().await);
    assert!(world.tick().await);
    assert_eq!(world.posts(), 2);
    assert!(world.announced("old-07").await);
    assert!(!world.announced("old-08").await);
    world.close().await;
}

/// Nobody can tell from the saved state whether the older version posted, so
/// even a draw from seconds ago waits for a look at the channel.
#[tokio::test]
async fn a_recent_draw_of_an_older_version_waits_for_staff() {
    for (winners, posted) in [(1, 0), (1, 1), (MANY, 0), (MANY, 1), (MANY, 2)] {
        let Some(world) = World::start().await else {
            return;
        };
        world.drawn_by_older_version("older", winners, posted).await;
        for seconds in [0, 15, 60] {
            world.pass(seconds).await;
            let (saved, writes) = (world.saved().await, world.writes());
            assert!(world.tick().await);
            assert_eq!(world.writes(), writes, "{posted} posts were there");
            assert_eq!(world.saved().await, saved);
        }
        let older = world.held("older").await.unwrap();
        assert_eq!(world.release(&older, posted).await, 1);
        assert!(world.tick().await);
        assert_eq!(world.named(winners), vec![1; winners as usize]);
        assert!(world.announced("older").await);
        world.close().await;
    }
}

#[tokio::test]
async fn a_cleared_receipt_never_leads_to_a_second_post() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("cleared", MANY).await;
    assert!(world.tick().await);
    let clear = "UPDATE giveaways SET announced_at = NULL";
    world.run(clear.into()).await;
    // Discord still knows every nonce, so sending again only confirms.
    for _ in 0..2 {
        world.tick().await;
        world.pass(15).await;
    }
    assert!(world.announced("cleared").await);
    assert_eq!(world.named(MANY), [1; MANY as usize]);

    world.pass(86_400).await;
    world.run(clear.into()).await;
    let writes = world.writes();
    world.tick().await;
    assert_eq!(world.writes(), writes);
    assert!(world.held("cleared").await.is_some());
    world.close().await;
}

#[tokio::test]
async fn staff_cannot_release_a_giveaway_that_is_not_held() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn("retried", 1).await;
    world.script_posts([Reply::AcceptThenLose]);
    assert!(!world.tick().await);
    world.pass(LANE_LEASE).await;
    let retried = world.not_held("retried").await;
    assert_eq!(world.release(&retried, 0).await, 0);
    assert!(world.tick().await);
    let finished = world.not_held("retried").await;
    assert_eq!(world.release(&finished, 0).await, 0);

    world.drawn("refused", 1).await;
    world.script_posts([Reply::Refuse(403)]);
    assert!(!world.tick().await);
    world.pass(86_400).await;
    let refused = world.not_held("refused").await;
    assert_eq!(world.release(&refused, 1).await, 0);
    assert!(world.tick().await);
    assert_eq!(world.posts(), 2);
    world.close().await;
}

#[tokio::test]
async fn staff_cannot_release_a_selection_that_is_out_of_date() {
    let Some(world) = World::start().await else {
        return;
    };
    world.drawn_by_older_version("twice", 1, 1).await;
    world.pass(60).await;
    let selected = world.held("twice").await.unwrap();
    assert_eq!(world.release(&selected, 1).await, 1);
    assert_eq!(world.release(&selected, 0).await, 0, "released already");
    assert!(world.tick().await);
    assert_eq!(world.release(&selected, 0).await, 0, "finished already");
    assert_eq!(world.posts(), 1);

    // The release goes out and its answer is lost, then somebody uses the
    // selection from before it.
    world.drawn_by_older_version("again", 1, 0).await;
    world.pass(60).await;
    let selected = world.held("again").await.unwrap();
    assert_eq!(world.release(&selected, 0).await, 1);
    world.script_posts([Reply::AcceptThenLose]);
    assert!(!world.tick().await);
    assert_eq!(world.release(&selected, 0).await, 0, "being sent");
    world.pass(600).await;
    assert_eq!(world.release(&selected, 0).await, 0, "held anew");
    assert_eq!(world.posts(), 2);
    world.close().await;
}

#[tokio::test]
async fn a_reroll_always_wins_against_a_release() {
    let Some(world) = World::start().await else {
        return;
    };
    // The reroll comes after the selection.
    world.drawn_by_older_version("stale", 1, 1).await;
    world.pass(60).await;
    let selected = world.held("stale").await.unwrap();
    let row = store::get_giveaway(world.pool(), GUILD, "stale").await;
    let next = round(&row.unwrap().unwrap(), 1, 1);
    store::insert_reroll_draw(world.pool(), &next)
        .await
        .unwrap();
    assert_eq!(world.release(&selected, 1).await, 0);
    assert!(world.tick().await);
    let posts = world.contents();
    assert_eq!(posts.len(), 2);
    assert!(posts[1].contains(&next.seed));

    // Both happen at once, in whatever order the database takes them.
    for race in 0..10 {
        let id = format!("race-{race}");
        world.drawn_by_older_version(&id, 1, 1).await;
        world.pass(60).await;
        let selected = world.held(&id).await.unwrap();
        let row = store::get_giveaway(world.pool(), GUILD, &id).await;
        let next = round(&row.unwrap().unwrap(), 1, 1);
        let before = world.posts();
        let (_, rerolled) = tokio::join!(
            world.release(&selected, 1),
            store::insert_reroll_draw(world.pool(), &next)
        );
        rerolled.unwrap();
        assert!(world.tick().await);
        let posts = world.contents();
        assert_eq!(posts.len(), before + 1);
        assert!(posts[before].contains(&next.seed));
        assert!(world.announced(&id).await);
    }
    world.close().await;
}

/// This test uses only what the version before this one also has, so it runs
/// against that version as well.
#[tokio::test]
async fn an_older_version_sees_nothing_of_what_staff_parked_for_it() {
    let Some(world) = World::start().await else {
        return;
    };
    for id in ["owed", "held", "older"] {
        world.drawn(id, 1).await;
    }
    world.save("owed", "'announce:0:0'", "NULL").await;
    world.save("held", "'announce:0:0'", "now()").await;
    world.save("older", "NULL", "NULL").await;
    world.giveaway("overdue").await;
    world.pass(TOO_LATE).await;
    world.giveaway("running").await;
    world
        .run("UPDATE giveaways SET ends_at = now() + interval '1 day' WHERE id = 'running'".into())
        .await;
    assert_eq!(world.run(Staff::Park.sql()).await, 4);
    // Deleted cards are how the older version gets to the winners posts.
    world.discord.lock().unwrap().edit_replies = [404; 4].into();
    let saved = world.saved().await;
    assert!(world.tick().await);
    assert_eq!(world.writes(), [""; 0]);
    assert_eq!(world.saved().await, saved);
    world.close().await;
}

#[tokio::test]
async fn coming_back_from_an_older_version_repeats_nothing() {
    let Some(world) = World::start().await else {
        return;
    };
    for id in ["owed", "held", "rerolled"] {
        world.drawn(id, 1).await;
        world.save(id, "'announce:0:0'", "NULL").await;
    }
    world.save("held", "'announce:0:0'", "now()").await;
    world.giveaway("overdue").await;
    world
        .run(
            "UPDATE giveaways SET ends_at = now() - interval '60 days' WHERE id = 'overdue'".into(),
        )
        .await;
    world.pass(600).await;
    let saved = world.saved().await;
    world.run(Staff::Park.sql()).await;
    world.run(Staff::Restore.sql()).await;
    assert_eq!(world.saved().await, saved, "parking loses nothing");

    // This time the older version runs in between. It rerolls one parked
    // giveaway, and posts another that somebody forgot to park.
    world.run(Staff::Park.sql()).await;
    let row = store::get_giveaway(world.pool(), GUILD, "rerolled").await;
    let next = round(&row.unwrap().unwrap(), 1, 1);
    store::insert_reroll_draw(world.pool(), &next)
        .await
        .unwrap();
    world.drawn_by_older_version("forgotten", 1, 1).await;
    world.save("forgotten", "'announce:0:0'", "NULL").await;
    world.run(Staff::Restore.sql()).await;
    world.pass(60).await;
    let before = world.posts();
    world.tick().await;
    assert_eq!(world.posts(), before + 1);
    assert!(world.announced("owed").await);
    for id in ["held", "rerolled", "forgotten"] {
        assert!(world.held(id).await.is_some(), "{id}");
    }
    let overdue = staff_command("end", "overdue");
    world.runtime().command(&overdue).await;
    assert_eq!(world.posts(), before + 2);
    world.close().await;
}
