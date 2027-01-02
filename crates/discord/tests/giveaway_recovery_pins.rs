//! Builder pins for the giveaway review hardening: each test kills the
//! revert mutant of one round-1 review fix.
//!
//! The protected `giveaway_timed_draw_acceptance` corpus cannot produce the
//! discriminating inputs (its member table answers only 200/404 and every
//! write succeeds), and the builder must never edit that file. These tests
//! re-create the same MockRest + disposable-database shape in a
//! builder-owned module: a member outage aborts the draw instead of
//! shrinking it, a two-winner single reroll keeps the full winner set, a
//! corrupt row holds its claim while later-due rows still draw, and a
//! refused or pending entry message never wedges the winners post. The
//! reroll recovery pin also checks that the interaction reopens the pending
//! marker before a refused winners post; the store-level atomicity pin lives
//! in `crates/core/tests/giveaway_store.rs`.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;
#[path = "support/lane_relay.rs"]
mod lane_relay;

use std::collections::{BTreeSet, HashMap};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use common::{MockRest, ResponseGate, RestRequest, ScriptedResponse};
use lane_relay::LaneRelay;
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, Pool, Postgres, Row};
use twilight_model::application::interaction::Interaction;
use two_bot_core::{
    commands::PERM_MANAGE_GUILD,
    giveaway_store,
    lfg::{self, LfgPost, LfgStatus},
    lfg_store,
    send_admission::{PgSendAdmission, SendAdmission as _},
    ClassifierConfig, InteractionRouter, RouterGates,
};
use two_bot_discord::{
    giveaway::{GiveawayJobError, GiveawayRuntime},
    interactions::InteractionRuntime,
    lfg_interactions::LfgInteractions,
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const MOD: &str = "1550102030405060811";
const ALICE: &str = "1550102030405060821";
const BOB: &str = "1550102030405060822";
const CAROL: &str = "1550102030405060823";

/// Taken by a test that keeps the bot's giveaway lock for seconds, and by one
/// that needs that lock while a reply is held back. The bot stops waiting for
/// the reply after five seconds.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn router() -> InteractionRouter {
    InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD.parse().unwrap()),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: true,
        voice_assistant: true,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    })
}

fn slash(id: u64, user: &str, name: &str, permissions: u64, options: Value) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": id.to_string(), "token": "mock-giveaway-token", "type": 2,
        "version": 1, "attachment_size_limit": 10485760, "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": permissions.to_string(), "roles": [],
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": user, "username": "member", "discriminator": "0"}},
        "data": {"id": "4444", "name": name, "type": 1, "options": options,
            "resolved": {"users": {
                MOD: {"id": MOD, "username": "mod", "discriminator": "0"},
                ALICE: {"id": ALICE, "username": "alice", "discriminator": "0"},
                BOB: {"id": BOB, "username": "bob", "discriminator": "0"},
                CAROL: {"id": CAROL, "username": "carol", "discriminator": "0"}
            }}}
    }))
    .expect("wire interaction")
}

fn button(id: u64, user: &str, custom_id: &str) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": id.to_string(), "token": "mock-giveaway-token", "type": 3,
        "version": 1, "attachment_size_limit": 10485760, "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "0", "roles": [],
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": user, "username": "member", "discriminator": "0"}},
        "data": {"custom_id": custom_id, "component_type": 2}
    }))
    .expect("wire component interaction")
}

fn subcommand(name: &str, options: Value) -> Value {
    json!([{"name": name, "type": 1, "options": options}])
}

fn create_options(prize: &str, duration_minutes: i64, winners: i64) -> Value {
    subcommand(
        "create",
        json!([
            {"name": "prize", "type": 3, "value": prize},
            {"name": "duration-minutes", "type": 4, "value": duration_minutes},
            {"name": "winners", "type": 4, "value": winners},
            {"name": "channel", "type": 7, "value": CHANNEL},
        ]),
    )
}

fn id_options(sub: &str, giveaway: &str) -> Value {
    subcommand(sub, json!([{"name": "id", "type": 3, "value": giveaway}]))
}

fn single_reroll_options(giveaway: &str, user: &str) -> Value {
    subcommand(
        "reroll",
        json!([
            {"name": "id", "type": 3, "value": giveaway},
            {"name": "user", "type": 6, "value": user},
        ]),
    )
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy(
        "mock-token-not-a-credential".to_owned(),
        Some(mock.origin()),
    )
    .unwrap()
}

fn runtime(pool: &Pool<Postgres>, mock: &MockRest) -> InteractionRuntime {
    InteractionRuntime::with_router(
        router(),
        pool.clone(),
        executor(mock),
        0,
        ClassifierConfig::default(),
    )
}

#[derive(Clone)]
enum MemberAnswer {
    Current(Vec<String>),
    Outage,
}

/// Path-routed mock: interaction callbacks 204, membership reads per the
/// table (unlisted members read back as current with no roles), every other
/// write an ID-bearing 200 receipt. When `fail_edits` is set, every PATCH
/// answers 404, simulating a deleted entry message.
async fn start_mock(
    members: HashMap<String, MemberAnswer>,
    fail_edits: Arc<AtomicBool>,
) -> MockRest {
    start_mock_with_post_failure(members, fail_edits, Arc::new(AtomicBool::new(false))).await
}

/// Refuse only channel posts, not the interaction callback, response edit,
/// or entry-message edit. Toggle after round zero has actually announced.
async fn start_mock_with_post_failure(
    members: HashMap<String, MemberAnswer>,
    fail_edits: Arc<AtomicBool>,
    fail_posts: Arc<AtomicBool>,
) -> MockRest {
    MockRest::with_responder(move |request: &RestRequest| {
        if request.method == "POST"
            && request.path == channel_path()
            && fail_posts.load(Ordering::SeqCst)
        {
            return ScriptedResponse::status(403);
        }
        if request.path.contains("/interactions/") {
            return ScriptedResponse::status(204);
        }
        if request.method == "PATCH" && fail_edits.load(Ordering::SeqCst) {
            return ScriptedResponse::status(404);
        }
        if let Some(user) = request
            .path
            .strip_prefix("/api/v10/guilds/")
            .and_then(|rest| rest.strip_prefix(GUILD))
            .and_then(|rest| rest.strip_prefix("/members/"))
        {
            match members.get(user) {
                Some(MemberAnswer::Current(roles)) => {
                    return ScriptedResponse::json(
                        200,
                        json!({"user": {"id": user}, "roles": roles}),
                    );
                }
                Some(MemberAnswer::Outage) => return ScriptedResponse::status(500),
                None => {
                    return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
                }
            }
        }
        ScriptedResponse::json(200, json!({"id": "99"}))
    })
    .await
}

struct Fixture {
    db: TestDatabase,
}

impl Fixture {
    fn pool(&self) -> &Pool<Postgres> {
        self.db.pool()
    }

    async fn close(self) {
        self.db.close().await.expect("drop test database");
    }
}

async fn pool() -> Option<Fixture> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => {
            eprintln!("skipped giveaway recovery pins: TWO_TEST_DATABASE_URL not set");
            return None;
        }
        Err(_) => panic!("test URL must be Unicode"),
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create guarded disposable test database; no credential fallback");
    sqlx::raw_sql(ROUNDS_ARE_15_SECONDS_APART)
        .execute(db.pool())
        .await
        .expect("age the searches of earlier rounds");
    Some(Fixture { db })
}

/// Most tests here run the rounds of the job right after each other. The bot runs them
/// 15 seconds apart, so the search of an earlier round is that old.
const ROUNDS_ARE_15_SECONDS_APART: &str = "
    CREATE FUNCTION earlier_round() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
      UPDATE automation_audit_log SET created_at = created_at - interval '15 seconds'
       WHERE id = NEW.id;
      RETURN NULL;
    END $$;
    CREATE TRIGGER earlier_round AFTER INSERT OR UPDATE ON automation_audit_log
      FOR EACH ROW WHEN (NEW.action = 'history.search' AND pg_trigger_depth() = 0)
      EXECUTE FUNCTION earlier_round()";
const IN_REAL_TIME: &str = "DROP TRIGGER earlier_round ON automation_audit_log";
const A_ROUND_LATER: &str =
    "UPDATE automation_audit_log SET created_at = created_at - interval '15 seconds'";

async fn handled(pool: &Pool<Postgres>, mock: &MockRest, interaction: &Interaction, what: &str) {
    let ok = runtime(pool, mock)
        .handle(interaction)
        .await
        .expect("handler executes");
    assert!(ok, "{what}: giveaway interaction must be handled");
}

async fn create_giveaway(
    pool: &Pool<Postgres>,
    mock: &MockRest,
    id: u64,
    prize: &str,
    duration_minutes: i64,
    winners: i64,
) -> String {
    let interaction = slash(
        id,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        create_options(prize, duration_minutes, winners),
    );
    handled(pool, mock, &interaction, "create").await;
    let found: String =
        sqlx::query_scalar("SELECT id FROM giveaways WHERE guild_id = $1 AND prize = $2")
            .bind(GUILD)
            .bind(prize)
            .fetch_one(pool)
            .await
            .expect("created giveaway row");
    found
}

async fn enter(pool: &Pool<Postgres>, mock: &MockRest, id: u64, user: &str, giveaway: &str) {
    let interaction = button(id, user, &format!("gw:{giveaway}"));
    handled(pool, mock, &interaction, "entry").await;
}

async fn force_due(pool: &Pool<Postgres>, giveaway: &str, minutes_ago: i64) {
    sqlx::query(
        "UPDATE giveaways SET ends_at = now() - ($3::bigint * interval '1 minute') \
         WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(giveaway)
    .bind(minutes_ago)
    .execute(pool)
    .await
    .expect("force due");
}

struct GiveawayRow {
    message_id: String,
    claim_open: bool,
    announced: bool,
}

async fn giveaway_row(pool: &Pool<Postgres>, giveaway: &str) -> GiveawayRow {
    let row = sqlx::query(
        "SELECT message_id::text AS message_id, \
                claim_token IS NOT NULL AS claim_open, \
                announced_at IS NOT NULL AS announced \
         FROM giveaways WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(giveaway)
    .fetch_one(pool)
    .await
    .expect("read giveaway row");
    GiveawayRow {
        message_id: row.get("message_id"),
        claim_open: row.get("claim_open"),
        announced: row.get("announced"),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DrawRow {
    draw_no: i64,
    seed: String,
    winners: Vec<String>,
    reroll_kind: Option<String>,
}

async fn draw_rows(pool: &Pool<Postgres>, giveaway: &str) -> Vec<DrawRow> {
    let rows: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT draw_no::bigint, seed::text, winner_ids::text, reroll_kind::text \
         FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2 ORDER BY draw_no",
    )
    .bind(GUILD)
    .bind(giveaway)
    .fetch_all(pool)
    .await
    .expect("read draw rows");
    rows.into_iter()
        .map(|(draw_no, seed, winners, reroll_kind)| DrawRow {
            draw_no,
            seed,
            winners: serde_json::from_str(&winners).expect("winner ids parse"),
            reroll_kind,
        })
        .collect()
}

fn channel_path() -> String {
    format!("/api/v10/channels/{CHANNEL}/messages")
}

fn message_path(message_id: &str) -> String {
    format!("/api/v10/channels/{CHANNEL}/messages/{message_id}")
}

fn live_edits() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[tokio::test]
async fn member_outage_aborts_the_tick_with_no_draw_row() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let mut members = HashMap::new();
    members.insert(ALICE.to_owned(), MemberAnswer::Current(Vec::new()));
    members.insert(BOB.to_owned(), MemberAnswer::Outage);
    let mock = start_mock(members, live_edits()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 101, "Outage Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 102, ALICE, &gid).await;
    enter(fixture.pool(), &mock, 103, BOB, &gid).await;
    force_due(fixture.pool(), &gid, 1).await;
    let outcome = runtime(fixture.pool(), &mock).tick_giveaways().await;
    assert!(
        matches!(outcome, Err(GiveawayJobError::Rest(_))),
        "a 500 member read must abort the draw, never shrink it: {outcome:?}"
    );
    assert!(
        draw_rows(fixture.pool(), &gid).await.is_empty(),
        "an aborted draw commits no row"
    );
    assert!(
        !giveaway_row(fixture.pool(), &gid).await.claim_open,
        "the aborted draw releases its claim for the next tick"
    );
    let member_gets = mock
        .requests()
        .iter()
        .filter(|request| {
            request.method == "GET" && request.path.ends_with(&format!("/members/{BOB}"))
        })
        .count();
    assert!(
        member_gets >= 2,
        "the outage is retried, not read once and excluded"
    );
    fixture.close().await;
}

#[tokio::test]
async fn single_reroll_on_two_winners_keeps_the_full_set() {
    let Some(fixture) = pool().await else {
        return;
    };
    let mock = start_mock(HashMap::new(), live_edits()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 201, "Two Seat Prize", 60, 2).await;
    enter(fixture.pool(), &mock, 202, ALICE, &gid).await;
    enter(fixture.pool(), &mock, 203, BOB, &gid).await;
    enter(fixture.pool(), &mock, 204, CAROL, &gid).await;
    let end = slash(
        205,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        id_options("end", &gid),
    );
    handled(fixture.pool(), &mock, &end, "end").await;
    let first = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].winners.len(), 2);
    let target = first[0].winners[0].clone();
    let kept = first[0].winners[1].clone();
    let single = slash(
        206,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        single_reroll_options(&gid, &target),
    );
    handled(fixture.pool(), &mock, &single, "reroll single").await;
    let second = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(second.len(), 2);
    assert_eq!(second[0], first[0], "reroll leaves the old row intact");
    assert_eq!(second[1].draw_no, 1);
    assert_eq!(
        second[1].reroll_kind,
        Some(format!("single:{target}")),
        "the round records its kind"
    );
    assert_eq!(
        second[1].winners.len(),
        2,
        "a single reroll stores the full next set, not the replacement alone"
    );
    assert!(
        second[1].winners.contains(&kept),
        "the kept winner survives the reroll"
    );
    assert!(
        !second[1].winners.contains(&target),
        "the replaced winner leaves the set"
    );
    let again = slash(
        207,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        single_reroll_options(&gid, &kept),
    );
    handled(fixture.pool(), &mock, &again, "reroll kept").await;
    let third = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(
        third.len(),
        3,
        "the kept winner stays a valid reroll target"
    );
    assert_eq!(third[2].winners.len(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn reroll_reopens_pending_announcement_and_recovers_the_stored_round() {
    let Some(fixture) = pool().await else {
        return;
    };
    let fail_posts = Arc::new(AtomicBool::new(false));
    let mock = start_mock_with_post_failure(HashMap::new(), live_edits(), fail_posts.clone()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 601, "Reroll Recovery Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 602, ALICE, &gid).await;
    enter(fixture.pool(), &mock, 603, BOB, &gid).await;
    let end = slash(
        604,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        id_options("end", &gid),
    );
    handled(fixture.pool(), &mock, &end, "end").await;
    let first = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(first.len(), 1);
    assert!(
        giveaway_row(fixture.pool(), &gid).await.announced,
        "round zero must be announced so its stamp cannot hide a lost reroll"
    );
    assert!(giveaway_store::list_unannounced(fixture.pool(), GUILD, 25)
        .await
        .expect("initial recovery sweep")
        .is_empty());

    let before_reroll = mock.requests().len();
    fail_posts.store(true, Ordering::SeqCst);
    let reroll = slash(
        605,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        id_options("reroll", &gid),
    );
    handled(fixture.pool(), &mock, &reroll, "reroll with refused post").await;
    let pending_draws = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(
        pending_draws.len(),
        2,
        "reroll commits despite the refused post"
    );
    assert_eq!(pending_draws[0], first[0], "round zero stays intact");
    assert_eq!(pending_draws[1].draw_no, 1);
    assert_eq!(pending_draws[1].reroll_kind.as_deref(), Some("full"));
    assert!(
        !giveaway_row(fixture.pool(), &gid).await.announced,
        "the command must reopen the marker, not retain round zero's stamp"
    );
    let pending = giveaway_store::list_unannounced(fixture.pool(), GUILD, 25)
        .await
        .expect("pending reroll recovery sweep");
    assert_eq!(pending.len(), 1, "the refused reroll remains recoverable");
    assert_eq!(pending[0].id, gid);
    let requests = mock.requests();
    let refused_post = requests[before_reroll..]
        .iter()
        .find(|request| request.method == "POST" && request.path == channel_path())
        .expect("reroll attempted the winners post");
    assert!(
        String::from_utf8_lossy(&refused_post.body).contains(&pending_draws[1].seed),
        "the refused post belongs to the newly stored round"
    );
    let refused_body = refused_post.body.clone();

    let before_recovery = requests.len();
    fail_posts.store(false, Ordering::SeqCst);
    let summary = runtime(fixture.pool(), &mock)
        .tick_giveaways()
        .await
        .expect("retry the stored reroll announcement");
    assert_eq!(summary.drawn, 0, "recovery must never draw another round");
    assert_eq!(summary.announced, 1);
    assert_eq!(
        draw_rows(fixture.pool(), &gid).await,
        pending_draws,
        "recovery preserves both rounds, their seeds and their winners"
    );
    assert!(giveaway_row(fixture.pool(), &gid).await.announced);
    assert!(giveaway_store::list_unannounced(fixture.pool(), GUILD, 25)
        .await
        .expect("settled recovery sweep")
        .is_empty());
    let recovered_requests = mock.requests();
    let posts: Vec<_> = recovered_requests[before_recovery..]
        .iter()
        .filter(|request| request.method == "POST" && request.path == channel_path())
        .collect();
    assert_eq!(posts.len(), 1, "recovery delivers one winners post");
    assert_eq!(
        posts[0].body, refused_body,
        "recovery replays the stored announcement"
    );
    fixture.close().await;
}

async fn refuse_reroll_audit(fixture: &Fixture) -> (MockRest, String) {
    let mock = start_mock(HashMap::new(), live_edits()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 651, "Reroll Audit Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 652, ALICE, &gid).await;
    enter(fixture.pool(), &mock, 653, BOB, &gid).await;
    let end = slash(
        654,
        MOD,
        "giveaway",
        PERM_MANAGE_GUILD,
        id_options("end", &gid),
    );
    handled(fixture.pool(), &mock, &end, "end").await;
    sqlx::query(
        "ALTER TABLE automation_audit_log ADD CONSTRAINT refuse_reroll_audit \
         CHECK (action <> 'giveaway.reroll')",
    )
    .execute(fixture.pool())
    .await
    .expect("refuse the audit row");
    (mock, gid)
}

async fn reroll_reply(
    fixture: &Fixture,
    mock: &MockRest,
    id: u64,
    actor: &str,
    options: Value,
) -> String {
    let command = slash(id, actor, "giveaway", PERM_MANAGE_GUILD, options);
    handled(fixture.pool(), mock, &command, "reroll").await;
    let requests = mock.requests();
    let reply: Value = serde_json::from_slice(&requests.last().expect("reply").body).unwrap();
    reply["content"].as_str().expect("reply content").to_owned()
}

/// A saved full reroll must never read as a failure: staff who try again would
/// draw a second replacement for the same prize.
#[tokio::test]
async fn reroll_with_a_failed_audit_tells_staff_it_was_saved() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (mock, gid) = refuse_reroll_audit(&fixture).await;
    let reply = reroll_reply(&fixture, &mock, 655, MOD, id_options("reroll", &gid)).await;
    assert_eq!(draw_rows(fixture.pool(), &gid).await.len(), 2);
    assert_eq!(
        reply,
        "Giveaway rerolled; its announcement will retry shortly."
    );

    sqlx::query("ALTER TABLE automation_audit_log DROP CONSTRAINT refuse_reroll_audit")
        .execute(fixture.pool())
        .await
        .expect("audit storage is back");
    let summary = runtime(fixture.pool(), &mock)
        .tick_giveaways()
        .await
        .expect("the sweep announces the saved round");
    assert_eq!((summary.drawn, summary.announced), (0, 1));
    assert_eq!(draw_rows(fixture.pool(), &gid).await.len(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn another_moderator_cannot_displace_a_full_reroll_awaiting_audit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (mock, gid) = refuse_reroll_audit(&fixture).await;
    let full = id_options("reroll", &gid);
    let reply = reroll_reply(&fixture, &mock, 655, MOD, full.clone()).await;
    assert_eq!(
        reply,
        "Giveaway rerolled; its announcement will retry shortly."
    );
    let saved = draw_rows(fixture.pool(), &gid).await;
    let round = &saved[1];
    let second = reroll_reply(&fixture, &mock, 656, CAROL, full.clone()).await;
    assert!(second.starts_with("Giveaway not rerolled"), "{second}");

    sqlx::query("ALTER TABLE automation_audit_log DROP CONSTRAINT refuse_reroll_audit")
        .execute(fixture.pool())
        .await
        .unwrap();
    let non_winner = single_reroll_options(&gid, CAROL);
    assert_eq!(
        reroll_reply(&fixture, &mock, 657, MOD, non_winner).await,
        "That member is not a winner of this giveaway."
    );
    let named = single_reroll_options(&gid, &round.winners[0]);
    let replacement = reroll_reply(&fixture, &mock, 658, CAROL, named).await;
    assert!(
        replacement.starts_with("Giveaway not rerolled"),
        "{replacement}"
    );
    let runtime = runtime(fixture.pool(), &mock);
    assert_eq!(runtime.tick_giveaways().await.unwrap().announced, 1);
    assert_eq!(runtime.tick_giveaways().await.unwrap().announced, 0);
    assert_eq!(draw_rows(fixture.pool(), &gid).await, saved);
    let actor: Option<String> =
        sqlx::query_scalar("SELECT actor_id FROM automation_audit_log WHERE id = $1")
            .bind(format!("giveaway.reroll:{GUILD}:{gid}:{}", round.draw_no))
            .fetch_one(fixture.pool())
            .await
            .expect("audit for the promised round");
    assert_eq!(actor, None);
    let requests = mock.requests();
    let mut posts = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path == channel_path())
        .map(|r| String::from_utf8_lossy(&r.body))
        .filter(|body| body.contains(&round.seed));
    assert!(posts
        .next()
        .expect("promised round")
        .contains(&format!("<@{}>", round.winners[0])));
    assert!(posts.next().is_none());
    assert_eq!(
        reroll_reply(&fixture, &mock, 659, CAROL, full).await,
        "Giveaway rerolled."
    );
    fixture.close().await;
}

#[tokio::test]
async fn named_reroll_with_a_failed_audit_keeps_the_original_reply() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (mock, gid) = refuse_reroll_audit(&fixture).await;
    let draws = draw_rows(fixture.pool(), &gid).await;
    let named = single_reroll_options(&gid, &draws[0].winners[0]);
    assert_eq!(
        reroll_reply(&fixture, &mock, 655, MOD, named.clone()).await,
        "Giveaway unavailable; try again later."
    );
    assert_eq!(
        reroll_reply(&fixture, &mock, 656, MOD, named).await,
        "That member is not a winner of this giveaway."
    );
    assert_eq!(draw_rows(fixture.pool(), &gid).await.len(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn corrupt_row_holds_its_claim_while_later_rows_draw() {
    let Some(fixture) = pool().await else {
        return;
    };
    let mock = start_mock(HashMap::new(), live_edits()).await;
    let broken = create_giveaway(fixture.pool(), &mock, 301, "Corrupt Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 302, ALICE, &broken).await;
    let healthy = create_giveaway(fixture.pool(), &mock, 303, "Healthy Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 304, BOB, &healthy).await;
    force_due(fixture.pool(), &broken, 2).await;
    force_due(fixture.pool(), &healthy, 1).await;
    sqlx::query("UPDATE giveaways SET draw_nonce = 'damaged' WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind(&broken)
        .execute(fixture.pool())
        .await
        .expect("corrupt the nonce");
    let outcome = runtime(fixture.pool(), &mock).tick_giveaways().await;
    assert!(
        matches!(outcome, Err(GiveawayJobError::Announce)),
        "the corrupt row fails the tick loudly: {outcome:?}"
    );
    assert!(
        draw_rows(fixture.pool(), &broken).await.is_empty(),
        "the corrupt row draws nothing"
    );
    assert!(
        giveaway_row(fixture.pool(), &broken).await.claim_open,
        "the corrupt row holds its claim until lease expiry, \
         so the batch moves past it instead of reclaiming it"
    );
    assert_eq!(
        draw_rows(fixture.pool(), &healthy).await.len(),
        1,
        "the later-due giveaway still draws in the same tick"
    );
    assert!(
        giveaway_row(fixture.pool(), &healthy).await.announced,
        "the later-due giveaway still announces"
    );
    fixture.close().await;
}

#[tokio::test]
async fn announce_survives_a_definitively_refused_message_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let fail_edits = live_edits();
    let mock = start_mock(HashMap::new(), fail_edits.clone()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 401, "Deleted Message Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 402, ALICE, &gid).await;
    force_due(fixture.pool(), &gid, 1).await;
    let before = mock.requests().len();
    fail_edits.store(true, Ordering::SeqCst);
    let outcome = runtime(fixture.pool(), &mock).tick_giveaways().await;
    assert!(
        outcome.is_ok(),
        "a refused edit must not wedge the announce: {outcome:?}"
    );
    let row = giveaway_row(fixture.pool(), &gid).await;
    assert!(row.announced, "the draw still marks announced");
    let window = mock.requests();
    let window = &window[before..];
    assert!(
        window
            .iter()
            .any(|request| request.method == "PATCH"
                && request.path == message_path(&row.message_id)),
        "the edit was attempted and refused"
    );
    let draws = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(draws.len(), 1);
    let seed = draws[0].seed.clone();
    let winner = draws[0].winners[0].clone();
    assert!(
        window.iter().any(|request| {
            request.method == "POST"
                && request.path == channel_path()
                && String::from_utf8_lossy(&request.body).contains(&seed)
        }),
        "the winners post is delivered despite the refused edit"
    );
    let post = window
        .iter()
        .find(|request| {
            request.method == "POST"
                && request.path == channel_path()
                && String::from_utf8_lossy(&request.body).contains(&seed)
        })
        .expect("winners post present");
    assert!(
        String::from_utf8_lossy(&post.body).contains(&format!("<@{winner}>")),
        "the winners post mentions the winner"
    );
    fixture.close().await;
}

#[tokio::test]
async fn announce_skips_a_pending_entry_message() {
    let Some(fixture) = pool().await else {
        return;
    };
    let mock = start_mock(HashMap::new(), live_edits()).await;
    let gid = create_giveaway(fixture.pool(), &mock, 501, "Pending Message Prize", 60, 1).await;
    enter(fixture.pool(), &mock, 502, ALICE, &gid).await;
    force_due(fixture.pool(), &gid, 1).await;
    sqlx::query("UPDATE giveaways SET message_id = 'pending' WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind(&gid)
        .execute(fixture.pool())
        .await
        .expect("leave the message unconfirmed");
    let before = mock.requests().len();
    let outcome = runtime(fixture.pool(), &mock).tick_giveaways().await;
    assert!(
        outcome.is_ok(),
        "a pending message must not wedge the announce: {outcome:?}"
    );
    assert!(
        giveaway_row(fixture.pool(), &gid).await.announced,
        "the draw still marks announced"
    );
    let window = mock.requests();
    let window = &window[before..];
    assert!(
        !window.iter().any(|request| request.method == "PATCH"),
        "pending rows skip the edit entirely"
    );
    let draws = draw_rows(fixture.pool(), &gid).await;
    assert_eq!(draws.len(), 1);
    let seed = draws[0].seed.clone();
    assert!(
        window.iter().any(|request| {
            request.method == "POST"
                && request.path == channel_path()
                && String::from_utf8_lossy(&request.body).contains(&seed)
        }),
        "the winners post is delivered for a pending row"
    );
    fixture.close().await;
}

/// A stop between Discord accepting the entry message and the save of its id
/// leaves a button that refuses everyone. The bot looks for that message, and
/// it never posts a second one, whatever Discord lets it read.
#[tokio::test]
async fn a_lost_entry_message_is_attached_or_left_to_staff() {
    let Some(fixture) = pool().await else {
        return;
    };
    let card = |gid: &str, author: &str| {
        json!([{
            "id": "700", "channel_id": CHANNEL, "author": {"id": author},
            "components": [{"type": 1, "components": [
                {"type": 2, "custom_id": format!("gw:{gid}")}
            ]}],
        }])
    };
    // What Discord answers, and the saved message after that.
    let cases = [
        ("found", "700"),
        ("someone else's copy", "pending"),
        ("no Read Message History", "pending"),
        ("no View Channel", "pending"),
        ("outage", "pending"),
    ];
    for (number, (case, saved)) in (701..).zip(cases) {
        let answers = Arc::new(Mutex::new(ScriptedResponse::status(503)));
        let history = Arc::clone(&answers);
        let mock = MockRest::with_responder(move |request: &RestRequest| {
            if request.path.contains("/interactions/") {
                ScriptedResponse::status(204)
            } else if request.path.ends_with("/users/@me") {
                ScriptedResponse::json(200, json!({"id": "99", "bot": true}))
            } else if request.method == "GET" {
                history.lock().unwrap().clone()
            } else {
                ScriptedResponse::json(200, json!({"id": "99"}))
            }
        })
        .await;
        let giveaways = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
        let gid = create_giveaway(fixture.pool(), &mock, number, case, 60, 1).await;
        sqlx::query(
            "UPDATE giveaways SET message_id = 'pending', created_at = now() - interval '3 minutes'
              WHERE guild_id = $1 AND id = $2",
        )
        .bind(GUILD)
        .bind(&gid)
        .execute(fixture.pool())
        .await
        .expect("stop before the save");
        *answers.lock().unwrap() = match case {
            "found" => ScriptedResponse::json(200, card(&gid, "99")),
            "someone else's copy" => ScriptedResponse::json(200, card(&gid, "98")),
            "no Read Message History" => ScriptedResponse::json(200, json!([])),
            "no View Channel" => ScriptedResponse::status(403),
            _ => ScriptedResponse::status(503),
        };

        let look = giveaways.refresh(GUILD).await;
        assert_eq!(look.is_err(), case == "outage", "{case}: {look:?}");
        let _ = giveaways.refresh(GUILD).await;
        let row = giveaway_row(fixture.pool(), &gid).await;
        assert_eq!(row.message_id, saved, "{case}");
        let looks = |request: &&RestRequest| {
            request.method == "GET" && request.path.starts_with(&channel_path())
        };
        let count = mock.requests().iter().filter(looks).count();
        let clear = matches!(case, "found" | "someone else's copy");
        assert_eq!(count, if clear { 1 } else { 2 }, "{case}");

        *answers.lock().unwrap() = ScriptedResponse::json(200, card(&gid, "99"));
        let _ = giveaways.refresh(GUILD).await;
        let row = giveaway_row(fixture.pool(), &gid).await;
        let found = matches!(case, "found" | "outage");
        assert_eq!(row.message_id == "700", found, "{case}: after an answer");
        let posts = mock
            .requests()
            .iter()
            .filter(|request| request.method == "POST" && request.path == channel_path())
            .count();
        assert_eq!(posts, 1, "{case}: only the create posts");
        sqlx::query("DELETE FROM giveaways")
            .execute(fixture.pool())
            .await
            .expect("next case");
    }
    fixture.close().await;
}

/// Answers that a test sets: a history by its channel, an edit by its message,
/// and what a click gets by [`CLICK`].
type Answers = Arc<Mutex<HashMap<String, ScriptedResponse>>>;

const CLICK: &str = "click";
/// What Discord answers to every history read after the next one.
const LATER: &str = "later";

/// Discord with the answers of the test. It accepts everything else. The first
/// history waits for `gate`.
async fn start_answers(answers: &Answers, gate: Option<Arc<ResponseGate>>) -> MockRest {
    let (answers, gate) = (Arc::clone(answers), Mutex::new(gate));
    MockRest::with_gated_responder(move |request: &RestRequest| {
        if request.path.contains("/interactions/") {
            let answer = answers.lock().unwrap().get(CLICK).cloned();
            return (
                answer.unwrap_or_else(|| ScriptedResponse::status(204)),
                None,
            );
        }
        if request.path.ends_with("/users/@me") {
            let bot = json!({"id": "99", "bot": true});
            return (ScriptedResponse::json(200, bot), None);
        }
        if request.path.contains("/members/") {
            let member = json!({"user": {"id": ALICE}, "roles": []});
            return (ScriptedResponse::json(200, member), None);
        }
        let mut path = request.path.split('/').skip(4);
        let (channel, message) = (path.next().unwrap_or_default(), path.nth(1));
        let (key, gate) = match request.method.as_str() {
            "GET" => (channel, gate.lock().unwrap().take()),
            "PATCH" => (message.unwrap_or_default(), None),
            _ => ("", None),
        };
        let mut answers = answers.lock().unwrap();
        let answer = answers.get(key).cloned();
        if request.method == "GET" {
            if let Some(later) = answers.remove(LATER) {
                answers.insert(key.to_owned(), later);
            }
        }
        let accepted = || ScriptedResponse::json(200, json!({"id": "99"}));
        (answer.unwrap_or_else(accepted), gate)
    })
    .await
}

fn answer(answers: &Answers, key: &str, response: ScriptedResponse) {
    answers.lock().unwrap().insert(key.to_owned(), response);
}

/// The channel's history with the entry message of `giveaway` in it.
fn history_with(channel: &str, message: &str, giveaway: &str) -> ScriptedResponse {
    let button = json!({"type": 2, "custom_id": format!("gw:{giveaway}")});
    ScriptedResponse::json(
        200,
        json!([{
            "id": message, "channel_id": channel, "author": {"id": "99"},
            "components": [{"type": 1, "components": [button]}],
        }]),
    )
}

const MINUTE: i64 = 60;

/// Give a giveaway its message and its deadline. `pending` is what a stop
/// before the save leaves behind.
async fn place(pool: &Pool<Postgres>, id: &str, channel: &str, message: &str, seconds: i64) {
    sqlx::query(
        "UPDATE giveaways SET channel_id = $3, message_id = $4,
                ends_at = now() + $5 * interval '1 second',
                created_at = now() - interval '3 minutes'
          WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(id)
    .bind(channel)
    .bind(message)
    .bind(seconds)
    .execute(pool)
    .await
    .expect("place giveaway");
}

fn edits_of(mock: &MockRest, message: &str) -> usize {
    let path = format!("/messages/{message}");
    let requests = mock.requests();
    let edits = requests.iter().filter(|request| request.method == "PATCH");
    edits
        .filter(|request| request.path.ends_with(&path))
        .count()
}

/// The executor of production, with the send lane that all jobs share.
fn production_executor(pool: &Pool<Postgres>, mock: &MockRest) -> ActionExecutor {
    let lane = PgSendAdmission::new(pool.clone(), "mock-token").unwrap();
    let (token, origin) = ("mock-token".to_owned(), Some(mock.origin()));
    ActionExecutor::with_admission(token, origin, Arc::new(lane)).unwrap()
}

fn clicks(pool: &Pool<Postgres>, rest: ActionExecutor) -> InteractionRuntime {
    let classifier = ClassifierConfig::default();
    InteractionRuntime::with_router(router(), pool.clone(), rest, 0, classifier)
}

fn production(pool: &Pool<Postgres>, mock: &MockRest) -> GiveawayRuntime {
    GiveawayRuntime::new(pool.clone(), production_executor(pool, mock))
}

async fn status_and_message(pool: &Pool<Postgres>, id: &str) -> (String, String) {
    sqlx::query_as("SELECT status, message_id FROM giveaways WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read giveaway")
}

async fn entries(pool: &Pool<Postgres>, id: &str) -> i64 {
    giveaway_store::entry_count(pool, GUILD, id)
        .await
        .expect("count entries")
}

async fn staff(pool: &Pool<Postgres>, mock: &MockRest, id: u64, command: &str, giveaway: &str) {
    let options = id_options(command, giveaway);
    let command = slash(id, MOD, "giveaway", PERM_MANAGE_GUILD, options);
    handled(pool, mock, &command, "staff command").await;
}

/// Every countdown edit has one durable try per bucket. A search for a lost
/// message must not use it up, so a round that has an edit to send does not
/// search. Rounds are 15 seconds apart, and the rate limit here ends before the
/// next one.
async fn a_failed_search_costs_no_countdown_edit(first: u64, failure: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(fixture.pool(), &mock, first, "Lost", 90, 1).await;
    let due = create_giveaway(fixture.pool(), &mock, first + 1, "Due", 90, 1).await;
    let later = create_giveaway(fixture.pool(), &mock, first + 2, "Later", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 9 * MINUTE).await;
    place(fixture.pool(), &due, CHANNEL, "750", 50 * MINUTE).await;
    place(fixture.pool(), &later, CHANNEL, "760", 90 * MINUTE).await;
    let created = mock.requests().len();
    answer(&answers, CHANNEL, failure);
    let giveaways = production(fixture.pool(), &mock);

    assert!(giveaways.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "750"), 1, "the edit goes first");
    let failed = giveaways.refresh(GUILD).await;
    assert!(
        matches!(failed, Err(GiveawayJobError::Rest(_))),
        "the job reports the failed search: {failed:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    place(fixture.pool(), &later, CHANNEL, "760", 50 * MINUTE).await;
    let edited = giveaways.refresh(GUILD).await;
    assert!(edited.is_ok(), "an edit during the outage: {edited:?}");
    assert_eq!(edits_of(&mock, "760"), 1);
    assert_eq!(status_and_message(fixture.pool(), &lost).await.1, "pending");

    answer(&answers, CHANNEL, history_with(CHANNEL, "700", &lost));
    for _ in 0..3 {
        let after = giveaways.refresh(GUILD).await;
        assert!(after.is_ok(), "after the outage: {after:?}");
    }
    assert_eq!(status_and_message(fixture.pool(), &lost).await.1, "700");
    for message in ["700", "750", "760"] {
        assert_eq!(edits_of(&mock, message), 1, "edits of {message}");
    }
    let requests = mock.requests();
    let posts = requests[created..].iter().filter(|r| r.method == "POST");
    assert_eq!(posts.count(), 0, "nothing is posted again");
    fixture.close().await;
}

#[tokio::test]
async fn a_search_that_gets_503_costs_no_countdown_edit() {
    a_failed_search_costs_no_countdown_edit(801, ScriptedResponse::status(503)).await;
}

#[tokio::test]
async fn a_search_that_gets_429_costs_no_countdown_edit() {
    let limited = ScriptedResponse::rate_limited(1.0, "1");
    a_failed_search_costs_no_countdown_edit(811, limited).await;
}

/// The giveaway with the fewest tries is searched next. Between equals the
/// newest goes first, and that is the one whose channel never answers here. It
/// keeps the other lost message from being found for one round only.
#[tokio::test]
async fn a_broken_channel_keeps_no_other_lost_message_from_being_found() {
    let Some(fixture) = pool().await else {
        return;
    };
    let other = "1550102030405060803";
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let broken = create_giveaway(fixture.pool(), &mock, 821, "Broken", 90, 1).await;
    let found = create_giveaway(fixture.pool(), &mock, 822, "Found", 90, 1).await;
    place(fixture.pool(), &found, other, "pending", 80 * MINUTE).await;
    place(fixture.pool(), &broken, CHANNEL, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, ScriptedResponse::status(503));
    answer(&answers, other, history_with(other, "710", &found));
    let giveaways = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let mut failures = 0;
    for _ in 0..3 {
        failures += usize::from(giveaways.refresh(GUILD).await.is_err());
    }
    assert_eq!(failures, 2, "the broken channel is tried again");
    let requests = mock.requests();
    let own_id = requests.iter().filter(|r| r.path.ends_with("/users/@me"));
    assert!(own_id.count() <= 1, "a failed page costs only that page");
    let row = giveaway_row(fixture.pool(), &found).await;
    assert_eq!(row.message_id, "710");
    fixture.close().await;
}

/// Staff pause the giveaway while the bot reads the channel. The message is
/// found but may not be attached until they resume it.
#[tokio::test]
async fn a_message_found_during_a_pause_is_attached_after_the_resume() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (answers, gate) = (Answers::default(), Arc::new(ResponseGate::default()));
    let mock = start_answers(&answers, Some(Arc::clone(&gate))).await;
    let lost = create_giveaway(fixture.pool(), &mock, 841, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, history_with(CHANNEL, "701", &lost));
    let created = mock.requests().len();

    let job = production(fixture.pool(), &mock);
    let search = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    staff(fixture.pool(), &mock, 842, "pause", &lost).await;
    assert!(!search.is_finished(), "the search is still on its way");
    gate.release();
    assert!(search.await.unwrap().is_ok());
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    let paused = ("paused".to_owned(), "pending".to_owned());
    assert_eq!(status_and_message(fixture.pool(), &lost).await, paused);
    enter(fixture.pool(), &mock, 843, ALICE, &lost).await;
    assert_eq!(entries(fixture.pool(), &lost).await, 0, "while paused");

    staff(fixture.pool(), &mock, 844, "resume", &lost).await;
    assert!(job.refresh(GUILD).await.is_ok());
    let open = ("open".to_owned(), "701".to_owned());
    assert_eq!(status_and_message(fixture.pool(), &lost).await, open);
    enter(fixture.pool(), &mock, 845, ALICE, &lost).await;
    enter(fixture.pool(), &mock, 846, ALICE, &lost).await;
    assert_eq!(entries(fixture.pool(), &lost).await, 1);
    let posted = mock.requests()[created..]
        .iter()
        .any(|request| request.method == "POST" && request.path == channel_path());
    assert!(!posted, "nothing is posted again");
    fixture.close().await;
}

/// Staff end the giveaway while the bot reads the channel. Its message still
/// looks open. The bot turns the button off, tries that again when Discord does
/// not answer, and leaves the saved row alone.
async fn a_giveaway_that_ends_during_its_search(first: u64, command: &str, status: &str) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (answers, gate) = (Answers::default(), Arc::new(ResponseGate::default()));
    let mock = start_answers(&answers, Some(Arc::clone(&gate))).await;
    let lost = create_giveaway(fixture.pool(), &mock, first, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    let message = first.to_string();
    answer(&answers, CHANNEL, history_with(CHANNEL, &message, &lost));
    answer(&answers, &message, ScriptedResponse::status(503));

    // Without the send lane, which an unclear edit would hold for a minute.
    let job = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let search = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    staff(fixture.pool(), &mock, first + 1, command, &lost).await;
    assert!(!search.is_finished(), "the search is still on its way");
    gate.release();
    let failed = search.await.unwrap();
    assert!(matches!(failed, Err(GiveawayJobError::Rest(_))));
    answers.lock().unwrap().remove(&message);
    let job = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    for _ in 0..3 {
        assert!(job.refresh(GUILD).await.is_ok());
    }

    assert_eq!(
        edits_of(&mock, &message),
        2,
        "one failed edit, then one more"
    );
    let path = format!("{}/{message}", channel_path());
    let requests = mock.requests();
    let edit = requests.iter().rfind(|request| request.path == path);
    let card: Value = serde_json::from_slice(&edit.expect("closing edit").body).unwrap();
    assert_eq!(card["components"][0]["components"][0]["disabled"], true);
    assert!(card["content"].as_str().unwrap().contains(status));
    enter(fixture.pool(), &mock, first + 2, ALICE, &lost).await;
    assert_eq!(entries(fixture.pool(), &lost).await, 0);
    let ended = (status.to_owned(), "pending".to_owned());
    assert_eq!(status_and_message(fixture.pool(), &lost).await, ended);
    fixture.close().await;
}

#[tokio::test]
async fn a_giveaway_cancelled_during_its_search_gets_its_message_closed() {
    a_giveaway_that_ends_during_its_search(851, "cancel", "cancelled").await;
}

#[tokio::test]
async fn a_giveaway_drawn_during_its_search_gets_its_message_closed() {
    a_giveaway_that_ends_during_its_search(861, "end", "drawn").await;
}

/// This covers only the lock that entries, commands and draws share. The job
/// here has no send lane. With one, see the next test.
#[tokio::test]
async fn a_search_does_not_hold_the_lock_that_entries_need() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (answers, gate) = (Answers::default(), Arc::new(ResponseGate::default()));
    let mock = start_answers(&answers, Some(Arc::clone(&gate))).await;
    let lost = create_giveaway(fixture.pool(), &mock, 831, "Lost", 90, 1).await;
    let open = create_giveaway(fixture.pool(), &mock, 832, "Open", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, history_with(CHANNEL, "831", &lost));
    let job = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let search = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    enter(fixture.pool(), &mock, 833, ALICE, &open).await;
    assert_eq!(entries(fixture.pool(), &open).await, 1);
    assert!(!search.is_finished(), "the entry waited for the search");
    gate.release();
    assert!(search.await.unwrap().is_ok());
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "831");
    fixture.close().await;
}

/// A click waits for the send lane for 2.5 seconds, so for one such reply but
/// not for two.
const SLOW: std::time::Duration = std::time::Duration::from_millis(1_500);

/// Longer than any call of the bot waits for an answer.
const NEVER: std::time::Duration = std::time::Duration::from_secs(60);

async fn sent(mock: &MockRest, path: &str) {
    let seen = async {
        while !mock.requests().iter().any(|r| r.path.contains(path)) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let limit = std::time::Duration::from_secs(10);
    let seen = tokio::time::timeout(limit, seen).await;
    assert!(seen.is_ok(), "no request to {path}");
}

/// A member clicks while a call of 1.5 seconds has the send lane. The database
/// answers the click late, just when the lane comes free. The member still gets
/// the receipt in time, and the entry counts without a second click.
async fn the_first_click_counts(pool: &Pool<Postgres>, mock: &MockRest, id: u64, giveaway: &str) {
    let connection = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .expect("connection of the click");
    let clicks = clicks(pool, production_executor(&connection, mock));
    let before = mock.requests().len();
    let clicked = tokio::time::Instant::now();
    let late = async {
        tokio::time::sleep(std::time::Duration::from_millis(1_400)).await;
        let _busy = connection.acquire().await.expect("busy connection");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    let click = button(id, ALICE, &format!("gw:{giveaway}"));
    let (handled, ()) = tokio::join!(clicks.handle(&click), late);
    assert!(handled.unwrap());
    assert_eq!(entries(pool, giveaway).await, 1, "the first click");
    let requests = mock.requests();
    let mut receipts = requests[before..]
        .iter()
        .filter(|request| request.path.ends_with("/callback"));
    let waited = receipts.next().expect("a receipt").received_at - clicked;
    assert!(waited.as_millis() < 2_500, "receipt after {waited:?}");
    assert!(receipts.next().is_none(), "one receipt");
}

/// Discord refuses every countdown edit after 1.5 seconds, and a member clicks
/// during the first one. The next round tries the next edit, and the one after
/// that searches.
#[tokio::test]
async fn the_first_click_counts_while_discord_refuses_every_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let lost_channel = "1550102030405060806";
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 911, "Open", 300, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 912, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, lost_channel, "pending", 90 * MINUTE).await;
    let history = history_with(lost_channel, "700", &lost);
    answer(&answers, lost_channel, history);
    for (id, minutes) in [(913, 30), (914, 40)] {
        let message = id.to_string();
        let due = create_giveaway(fixture.pool(), &mock, id, &message, 90, 1).await;
        place(fixture.pool(), &due, CHANNEL, &message, minutes * MINUTE).await;
        let refusal = ScriptedResponse::status(404).delayed(SLOW);
        answer(&answers, &message, refusal);
    }
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/913").await;
    the_first_click_counts(fixture.pool(), &mock, 961, &open).await;
    assert!(round.await.unwrap().is_err(), "the job reports the refusal");

    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_err());
    assert!(job.refresh(GUILD).await.is_ok());
    for message in ["913", "914"] {
        assert_eq!(edits_of(&mock, message), 1, "edits of {message}");
    }
    assert_eq!(status_and_message(fixture.pool(), &lost).await.1, "700");
    fixture.close().await;
}

/// A page of 100 messages by someone else, newest first, and the newest id. It
/// was sent `age` seconds ago.
fn busy_page(age: i64) -> (ScriptedResponse, u64) {
    let sent = time::OffsetDateTime::now_utc().unix_timestamp() - age;
    let newest = ((sent * 1_000 - 1_420_070_400_000) as u64) << 22;
    let message = |n: u64| {
        json!({"id": (newest - n).to_string(), "channel_id": CHANNEL,
               "author": {"id": "55"}, "components": []})
    };
    let page = (0..100).map(message).collect();
    (ScriptedResponse::json(200, page), newest)
}

/// The search of a busy channel takes many pages. One round reads one of them.
/// A countdown edit that is due then goes before the next page, and a click that
/// has no other calls to wait for comes after one page.
#[tokio::test]
async fn a_long_search_keeps_no_countdown_edit_and_no_click_waiting() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 931, "Open", 90, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 932, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    let (page, newest) = busy_page(2 * MINUTE);
    answer(&answers, CHANNEL, page.delayed(SLOW));
    let pages = || {
        let requests = mock.requests();
        let pages = requests
            .into_iter()
            .filter(|r| r.path.contains("/messages?"));
        pages.map(|request| request.path).collect::<Vec<_>>()
    };
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    the_first_click_counts(fixture.pool(), &mock, 933, &open).await;
    assert!(round.await.unwrap().is_ok());
    assert_eq!(pages().len(), 1, "one page in the round");

    let job = production(fixture.pool(), &mock);
    answer(&answers, CHANNEL, history_with(CHANNEL, "700", &lost));
    place(fixture.pool(), &open, CHANNEL, "750", 25).await;
    assert!(job.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "750"), 1, "the final countdown edit");
    assert_eq!(pages().len(), 1, "no page before that edit");
    assert!(job.refresh(GUILD).await.is_ok());
    let next = format!("after={newest}");
    assert!(pages()[1].contains(&next), "the search goes on");
    assert_eq!(status_and_message(fixture.pool(), &lost).await.1, "700");
    fixture.close().await;
}

/// Discord takes longer for the history than a click waits. The bot gives that
/// read up in time for the click and tries it again.
#[tokio::test]
async fn the_first_click_counts_during_a_search_that_gets_no_answer() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 891, "Open", 90, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 892, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    let history = || history_with(CHANNEL, "700", &lost);
    let late = history().delayed(std::time::Duration::from_secs(20));
    answer(&answers, CHANNEL, late);
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    let clicks = clicks(fixture.pool(), production_executor(fixture.pool(), &mock));
    let click = button(893, ALICE, &format!("gw:{open}"));
    assert!(clicks.handle(&click).await.unwrap());
    assert_eq!(entries(fixture.pool(), &open).await, 1, "the first click");
    assert!(round.await.unwrap().is_err(), "the job reports the read");

    answer(&answers, CHANNEL, history());
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    assert_eq!(status_and_message(fixture.pool(), &lost).await.1, "700");
    fixture.close().await;
}

/// Staff cancel the giveaway between two pages. Its message is still found, and
/// its button is turned off.
#[tokio::test]
async fn a_giveaway_cancelled_between_two_pages_gets_its_message_closed() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(fixture.pool(), &mock, 921, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, busy_page(2 * MINUTE).0);
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    staff(fixture.pool(), &mock, 922, "cancel", &lost).await;
    answer(&answers, CHANNEL, history_with(CHANNEL, "700", &lost));
    for _ in 0..3 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), 1, "the button is turned off once");
    let cancelled = ("cancelled".to_owned(), "pending".to_owned());
    assert_eq!(status_and_message(fixture.pool(), &lost).await, cancelled);
    fixture.close().await;
}

/// Staff cancel a giveaway while the bot looks for its message, so the search
/// ends with an edit that turns the button off. A waiting click goes first.
#[tokio::test]
async fn the_first_click_counts_before_a_slow_closing_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 941, "Open", 300, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 942, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 80 * MINUTE).await;
    let history = history_with(CHANNEL, "700", &lost);
    answer(&answers, CHANNEL, history.delayed(SLOW));
    let reply = ScriptedResponse::json(200, json!({"id": "700"}));
    answer(&answers, "700", reply.delayed(SLOW));
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    staff(fixture.pool(), &mock, 943, "cancel", &lost).await;
    the_first_click_counts(fixture.pool(), &mock, 944, &open).await;
    // The click also edits its giveaway's message. When that edit has the send
    // lane, the closing edit comes in the next round.
    let _ = round.await.unwrap();
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "700"), 1, "the button is turned off once");
    fixture.close().await;
}

/// How a giveaway of [`a_giveaway_that_ended_before_its_search`] ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Cancel,
    Early,
    Deadline,
}

/// Move a giveaway back in time, as if the bot had been down for that long.
async fn wait_for(pool: &Pool<Postgres>, id: &str, seconds: i64) {
    sqlx::query(
        "UPDATE giveaways SET created_at = created_at - $3 * interval '1 second',
                ends_at = ends_at - $3 * interval '1 second',
                updated_at = updated_at - $3 * interval '1 second'
          WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(id)
    .bind(seconds)
    .execute(pool)
    .await
    .expect("move giveaway back");
}

/// The channel's history with an entry message whose button is on or off.
fn history_with_button(message: &str, giveaway: &str, disabled: bool) -> ScriptedResponse {
    let button = json!({"type": 2, "custom_id": format!("gw:{giveaway}"), "disabled": disabled});
    ScriptedResponse::json(
        200,
        json!([{
            "id": message, "channel_id": CHANNEL, "author": {"id": "99"},
            "components": [{"type": 1, "components": [button]}],
        }]),
    )
}

/// The paths of the history pages that the bot has read.
fn pages_of(mock: &MockRest) -> Vec<String> {
    let requests = mock.requests().into_iter();
    let pages = requests.filter(|r| r.path.contains("/messages?"));
    pages.map(|request| request.path).collect()
}

/// A stop before the save of the message id, and then an end of the giveaway
/// before any search began. A short giveaway, staff or a long stop does that.
/// Nothing else knows the message, and its button still looks open. The bot
/// turns it off once. It does not draw or post again for that.
async fn a_giveaway_that_ended_before_its_search(
    id: u64,
    minutes: i64,
    down: i64,
    end: End,
    draw_first: bool,
) {
    let Some(fixture) = pool().await else {
        return;
    };
    let case = format!("{minutes} min, down {down} s, {end:?}, draw first {draw_first}");
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(pool, &mock, id, &case, minutes, 1).await;
    sqlx::query("UPDATE giveaways SET message_id = 'pending' WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind(&lost)
        .execute(pool)
        .await
        .expect("stop before the save");
    answer(&answers, CHANNEL, history_with_button("700", &lost, false));
    let created = mock.requests().len();
    // No send lane, because the winners post here gets no such answer.
    let job = GiveawayRuntime::new(pool.clone(), executor(&mock));

    wait_for(pool, &lost, down).await;
    match end {
        End::Cancel => staff(pool, &mock, id + 1, "cancel", &lost).await,
        End::Early => staff(pool, &mock, id + 1, "end", &lost).await,
        End::Deadline => {}
    }
    for _ in 0..2 {
        if draw_first {
            job.tick(GUILD).await.expect("draw");
            job.refresh(GUILD).await.expect("search");
        } else {
            job.refresh(GUILD).await.expect("search");
            job.tick(GUILD).await.expect("draw");
        }
    }
    let status = if end == End::Cancel {
        "cancelled"
    } else {
        "drawn"
    };
    assert_eq!(status_and_message(pool, &lost).await.0, status, "{case}");
    let draws = draw_rows(pool, &lost).await;
    wait_for(pool, &lost, 200).await;
    for _ in 0..4 {
        job.tick(GUILD).await.expect("draw");
        job.refresh(GUILD).await.expect("search");
    }

    let edits: Vec<Value> = mock.requests()[created..]
        .iter()
        .filter(|r| r.method == "PATCH" && r.path == message_path("700"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let button = |edit: &Value| edit["components"][0]["components"][0].clone();
    let off = edits.last().map(|edit| button(edit)["disabled"].clone());
    assert_eq!(off, Some(json!(true)), "{case}: the button is still on");
    let closing = edits.iter().filter(|edit| button(edit)["disabled"] == true);
    assert_eq!(closing.count(), 1, "{case}: turned off once");
    let content = edits.last().unwrap()["content"].as_str().unwrap();
    assert!(content.contains(status), "{case}: {content}");

    enter(pool, &mock, id + 2, ALICE, &lost).await;
    let reply = mock.requests().pop().expect("reply to the click");
    let reply = String::from_utf8_lossy(&reply.body).into_owned();
    assert!(reply.contains("closed or unavailable"), "{case}: {reply}");
    assert_eq!(entries(pool, &lost).await, 0, "{case}");
    assert_eq!(draw_rows(pool, &lost).await, draws, "{case}: one draw");
    let requests = mock.requests();
    let posts = requests[created..]
        .iter()
        .filter(|request| request.method == "POST" && request.path == channel_path());
    let winners_posts = usize::from(end != End::Cancel);
    assert_eq!(posts.count(), winners_posts, "{case}: posts");
    fixture.close().await;
}

#[tokio::test]
async fn a_lost_message_is_closed_after_a_cancel_at_47_seconds() {
    a_giveaway_that_ended_before_its_search(1010, 60, 47, End::Cancel, true).await;
    a_giveaway_that_ended_before_its_search(1015, 60, 47, End::Cancel, false).await;
}

#[tokio::test]
async fn a_lost_message_is_closed_after_staff_end_it_at_47_seconds() {
    a_giveaway_that_ended_before_its_search(1020, 60, 47, End::Early, true).await;
    a_giveaway_that_ended_before_its_search(1025, 60, 47, End::Early, false).await;
}

#[tokio::test]
async fn a_lost_message_of_a_one_minute_giveaway_is_closed() {
    a_giveaway_that_ended_before_its_search(1030, 1, 62, End::Deadline, true).await;
    a_giveaway_that_ended_before_its_search(1035, 1, 62, End::Deadline, false).await;
}

#[tokio::test]
async fn a_lost_message_of_a_two_minute_giveaway_is_closed() {
    a_giveaway_that_ended_before_its_search(1040, 2, 125, End::Deadline, true).await;
    a_giveaway_that_ended_before_its_search(1045, 2, 125, End::Deadline, false).await;
}

#[tokio::test]
async fn a_lost_message_is_closed_when_the_bot_was_down_past_the_deadline() {
    a_giveaway_that_ended_before_its_search(1050, 4, 300, End::Deadline, true).await;
    a_giveaway_that_ended_before_its_search(1055, 4, 300, End::Deadline, false).await;
}

/// The bot stopped after Discord took the closing edit. The next process finds
/// the message again, sees that its button is off and leaves it alone.
#[tokio::test]
async fn a_restart_repeats_no_closing_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(fixture.pool(), &mock, 1061, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    staff(fixture.pool(), &mock, 1062, "cancel", &lost).await;
    answer(&answers, CHANNEL, history_with_button("700", &lost, true));
    let job = production(fixture.pool(), &mock);
    for _ in 0..3 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(pages_of(&mock).len(), 1, "one page");
    assert_eq!(edits_of(&mock, "700"), 0, "nothing to turn off");
    fixture.close().await;
}

/// A bot without Read Message History gets an empty list. It reads the history of an
/// ended giveaway twice, because the first answer can be a mistake. Then it waits for ten
/// minutes. It changes nothing.
#[tokio::test]
async fn an_ended_giveaway_without_history_is_searched_twice_and_then_rests() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(fixture.pool(), &mock, 1066, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    staff(fixture.pool(), &mock, 1067, "cancel", &lost).await;
    answer(&answers, CHANNEL, ScriptedResponse::json(200, json!([])));
    let job = production(fixture.pool(), &mock);
    let before = mock.requests().len();
    for _ in 0..5 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(pages_of(&mock).len(), 2);
    let requests = mock.requests();
    assert!(requests[before..].iter().all(|r| r.method == "GET"));
    fixture.close().await;
}

/// The first read does not say whether the message is there. The next round reads again
/// and finds it.
#[tokio::test]
async fn one_unclear_answer_does_not_end_a_search() {
    let Some(fixture) = pool().await else {
        return;
    };
    let unclear = [
        ("403", ScriptedResponse::status(403)),
        ("404", ScriptedResponse::status(404)),
        ("empty", ScriptedResponse::json(200, json!([]))),
        ("no list", ScriptedResponse::json(200, json!({"id": "1"}))),
        (
            "unreadable row",
            ScriptedResponse::json(200, json!([{"id": "1"}])),
        ),
    ];
    let mut wrong = Vec::new();
    for (id, (case, first)) in (1701..).zip(unclear) {
        let answers = Answers::default();
        let mock = start_answers(&answers, None).await;
        let lost = create_giveaway(fixture.pool(), &mock, id, case, 90, 1).await;
        place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
        answer(&answers, CHANNEL, first);
        let message = id.to_string();
        answer(&answers, LATER, history_with(CHANNEL, &message, &lost));
        let job = production(fixture.pool(), &mock);
        for _ in 0..2 {
            assert!(job.refresh(GUILD).await.is_ok(), "{case}");
        }
        let saved = status_and_message(fixture.pool(), &lost).await.1;
        if saved != message {
            wrong.push(format!("{case}: {saved}"));
        }
        sqlx::query("DELETE FROM giveaways")
            .execute(fixture.pool())
            .await
            .expect("next case");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    fixture.close().await;
}

/// A create posts its message within two minutes. So a search reads only the
/// messages from around then, however old the giveaway is and however much was
/// written since. The bot's clock is 90 seconds ahead here. The id of the command has
/// the right time.
#[tokio::test]
async fn a_search_reads_only_the_minutes_around_the_create() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let day = 86_400;
    let command = busy_page(day).1;
    let lost = create_giveaway(fixture.pool(), &mock, command, "Lost", 9_000, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    wait_for(fixture.pool(), &lost, day - 3 * MINUTE - 90).await;
    staff(fixture.pool(), &mock, 1072, "cancel", &lost).await;
    let job = production(fixture.pool(), &mock);

    let (page, newest) = busy_page(day - MINUTE);
    answer(&answers, CHANNEL, page);
    assert!(job.refresh(GUILD).await.is_ok());
    let start = pages_of(&mock)[0].clone();
    let start = start
        .split_once("after=")
        .expect("the first page's start")
        .1;
    let start: u64 = start.split('&').next().unwrap().parse().unwrap();
    let sent_ms = (start >> 22) as i64 + 1_420_070_400_000;
    let age = time::OffsetDateTime::now_utc().unix_timestamp() - sent_ms / 1_000;
    assert!((day..day + 2 * MINUTE).contains(&age), "starts {age} s ago");

    answer(&answers, CHANNEL, busy_page(day - 10 * MINUTE).0);
    for _ in 0..3 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    let pages = pages_of(&mock);
    assert_eq!(pages.len(), 2, "no page after those minutes: {pages:?}");
    assert!(pages[1].contains(&format!("after={newest}")), "{pages:?}");
    fixture.close().await;
}

/// The bot saves how far a search came. A start does not begin again at the first page.
#[tokio::test]
async fn a_search_goes_on_after_a_restart() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let job = production(pool, &mock);
    let (page, newest) = busy_page(2 * MINUTE);
    let first = create_giveaway(pool, &mock, 1073, "First", 90, 1).await;
    place(pool, &first, CHANNEL, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, page);
    assert!(job.refresh(GUILD).await.is_ok());
    let saved = giveaway_store::search_progress(pool, GUILD, &first)
        .await
        .unwrap();
    assert_eq!(saved, Some(newest));

    // This process does not know the second one, as after a restart.
    let second = create_giveaway(pool, &mock, 1074, "Second", 90, 1).await;
    place(pool, &second, LOST_CHANNEL, "pending", 70 * MINUTE).await;
    giveaway_store::save_search_progress(pool, GUILD, &second, newest)
        .await
        .unwrap();
    let history = history_with(LOST_CHANNEL, "700", &second);
    answer(&answers, LOST_CHANNEL, history);
    assert!(job.refresh(GUILD).await.is_ok());
    assert!(pages_of(&mock)[1].contains(&format!("after={newest}")));
    assert_eq!(status_and_message(pool, &second).await.1, "700");
    let left = giveaway_store::search_progress(pool, GUILD, &second)
        .await
        .unwrap();
    assert_eq!(left, None);
    fixture.close().await;
}

/// A start looks again for messages of giveaways that ended in the last week,
/// not for all of them forever.
#[tokio::test]
async fn a_giveaway_that_ended_long_ago_is_not_searched() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    for (id, days, pages) in [(1081, 8, 0), (1083, 6, 1)] {
        let prize = id.to_string();
        let lost = create_giveaway(fixture.pool(), &mock, id, &prize, 90, 1).await;
        place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
        staff(fixture.pool(), &mock, id + 1, "cancel", &lost).await;
        wait_for(fixture.pool(), &lost, days * 86_400).await;
        answer(&answers, CHANNEL, history_with(CHANNEL, "700", &lost));
        let job = production(fixture.pool(), &mock);
        for _ in 0..2 {
            assert!(job.refresh(GUILD).await.is_ok());
        }
        assert_eq!(pages_of(&mock).len(), pages, "ended {days} days ago");
    }
    fixture.close().await;
}

/// Members wait for the message of an open giveaway, so its search goes before
/// those of ended ones.
#[tokio::test]
async fn an_open_giveaway_is_searched_before_ended_ones() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let other = "1550102030405060807";
    for id in [1091, 1093] {
        let prize = id.to_string();
        let ended = create_giveaway(fixture.pool(), &mock, id, &prize, 90, 1).await;
        place(fixture.pool(), &ended, CHANNEL, "pending", 70 * MINUTE).await;
        staff(fixture.pool(), &mock, id + 1, "cancel", &ended).await;
    }
    let open = create_giveaway(fixture.pool(), &mock, 1095, "Open", 90, 1).await;
    place(fixture.pool(), &open, other, "pending", 70 * MINUTE).await;
    answer(&answers, CHANNEL, ScriptedResponse::json(200, json!([])));
    answer(&answers, other, history_with(other, "710", &open));
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    assert_eq!(status_and_message(fixture.pool(), &open).await.1, "710");
    enter(fixture.pool(), &mock, 1096, ALICE, &open).await;
    assert_eq!(entries(fixture.pool(), &open).await, 1, "the button works");
    fixture.close().await;
}

/// Cancelled giveaways without a message id, each in its own channel. The first
/// is newer than the giveaway that they are copied from, and each is newer than
/// the one before.
async fn newer_lost_messages(pool: &Pool<Postgres>, lost: &str, count: i32) {
    sqlx::query(
        "INSERT INTO giveaways
         SELECT (jsonb_populate_record(g, jsonb_build_object(
                    'id', g.id || '-' || n, 'channel_id', (1660102030405000000 + n)::text,
                    'created_at', g.created_at + n * interval '1 millisecond'))).*
           FROM giveaways g, generate_series(1, $3) n WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(lost)
    .bind(count)
    .execute(pool)
    .await
    .expect("copy giveaway");
}

/// Every lost message gets its turn, however many newer ones there are and
/// whatever Discord says about those. Each round reads one page. An open giveaway
/// goes first, and one that is lost later does not wait for the old ones.
async fn an_old_lost_message_gets_its_turn(id: u64, newer: i32, history: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let case = format!("{newer} newer, {}", history.status);
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let lost = create_giveaway(pool, &mock, id, "Lost", 90, 1).await;
    place(pool, &lost, CHANNEL, "pending", 70 * MINUTE).await;
    staff(pool, &mock, id + 1, "cancel", &lost).await;
    newer_lost_messages(pool, &lost, newer).await;
    for n in 1..=newer {
        let channel = (1_660_102_030_405_000_000 + i64::from(n)).to_string();
        answer(&answers, &channel, history.clone());
    }
    answer(&answers, CHANNEL, history_with(CHANNEL, "700", &lost));
    let job = production(pool, &mock);
    let open = |id: u64, channel: &'static str, message: &'static str| {
        let (mock, answers) = (&mock, &answers);
        async move {
            let open = create_giveaway(pool, mock, id, message, 90, 1).await;
            place(pool, &open, channel, "pending", 80 * MINUTE).await;
            answer(answers, channel, history_with(channel, message, &open));
            open
        }
    };

    let first = open(id + 2, "1550102030405060807", "710").await;
    job.refresh(GUILD).await.expect("the open giveaway's page");
    assert_eq!(status_and_message(pool, &first).await.1, "710", "{case}");
    let mut rounds = 0;
    while edits_of(&mock, "700") == 0 && rounds < newer + 50 {
        if rounds == 40 {
            let later = open(id + 3, "1550102030405060808", "720").await;
            job.refresh(GUILD).await.expect("the later giveaway's page");
            assert_eq!(status_and_message(pool, &later).await.1, "720", "{case}");
        }
        let pages = pages_of(&mock).len();
        let _ = job.refresh(GUILD).await;
        rounds += 1;
        assert_eq!(pages_of(&mock).len(), pages + 1, "{case}: one page a round");
    }
    assert_eq!(edits_of(&mock, "700"), 1, "{case}: after {rounds} rounds");
    assert_eq!(rounds, newer + 1, "{case}: each once before any twice");

    let pages = pages_of(&mock).len();
    for _ in 0..3 {
        let _ = job.refresh(GUILD).await;
    }
    assert_eq!(pages_of(&mock).len(), pages + 3, "{case}: read again");
    assert_eq!(edits_of(&mock, "700"), 1, "{case}: turned off once");
    fixture.close().await;
}

#[tokio::test]
async fn an_old_lost_message_gets_its_turn_after_empty_channels() {
    let empty = ScriptedResponse::json(200, json!([]));
    let case = |id, newer| an_old_lost_message_gets_its_turn(id, newer, empty.clone());
    tokio::join!(case(1110, 99), case(1120, 100), case(1130, 101));
}

#[tokio::test]
async fn an_old_lost_message_gets_its_turn_after_failing_channels() {
    let failure = ScriptedResponse::status(503);
    let case = |id, newer| an_old_lost_message_gets_its_turn(id, newer, failure.clone());
    tokio::join!(case(1140, 99), case(1150, 100), case(1160, 101));
}

/// An open giveaway whose message is known, and a cancelled one whose message is
/// lost in another channel. `production` reads that channel in its first round.
async fn open_and_lost(
    fixture: &Fixture,
    mock: &MockRest,
    answers: &Answers,
    id: u64,
) -> [String; 2] {
    let pool = fixture.pool();
    let open = create_giveaway(pool, mock, id, "Open", 300, 1).await;
    let lost = create_giveaway(pool, mock, id + 1, "Lost", 90, 1).await;
    place(pool, &lost, LOST_CHANNEL, "pending", 90 * MINUTE).await;
    staff(pool, mock, id + 2, "cancel", &lost).await;
    answer(
        answers,
        LOST_CHANNEL,
        history_with(LOST_CHANNEL, "700", &lost),
    );
    [open, lost]
}

const LOST_CHANNEL: &str = "1550102030405060806";

/// Discord answers the edit that turns a lost button off with 503. That says
/// nothing about other channels. So the next click still counts and gets its
/// answer, and the next countdown edit still goes out. When Discord accepts edits
/// again, the button is turned off once.
#[tokio::test]
async fn a_closing_edit_that_gets_503_costs_no_click_and_no_countdown_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, _] = open_and_lost(&fixture, &mock, &answers, 1201).await;
    answer(&answers, "700", ScriptedResponse::status(503));
    let job = production(pool, &mock);
    let clicks = clicks(pool, production_executor(pool, &mock));
    for (round, member) in (1..=4).zip(1_550_102_030_405_061_000_u64..) {
        while edits_of(&mock, "700") < round {
            let _ = job.refresh(GUILD).await;
        }
        let click = button(member, &member.to_string(), &format!("gw:{open}"));
        assert!(clicks.handle(&click).await.unwrap());
        assert_eq!(entries(pool, &open).await, round as i64, "click {round}");
        let reply = mock.requests().pop().expect("reply to the click");
        let reply = String::from_utf8_lossy(&reply.body).into_owned();
        assert!(reply.contains("You entered"), "click {round}: {reply}");
    }
    let due = create_giveaway(pool, &mock, 1204, "1204", 90, 1).await;
    place(pool, &due, CHANNEL, "1204", 50 * MINUTE).await;
    assert!(job.refresh(GUILD).await.is_ok(), "the countdown edit");
    assert_eq!(edits_of(&mock, "1204"), 1, "the countdown edit");

    answers.lock().unwrap().remove("700");
    for _ in 0..30 {
        let _ = job.refresh(GUILD).await;
    }
    assert_eq!(edits_of(&mock, "700"), 5, "turned off, and then left alone");
    fixture.close().await;
}

/// The closing edit worked, but the bot gets an answer that does not say so. It
/// looks at the message before it edits it again.
async fn a_closing_edit_that_took_effect_is_not_repeated(id: u64, response: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    answer(&answers, "700", response);
    let job = production(fixture.pool(), &mock);
    while edits_of(&mock, "700") == 0 {
        let _ = job.refresh(GUILD).await;
    }
    let off = json!({"type": 2, "custom_id": format!("gw:{lost}"), "disabled": true});
    let history = json!([{
        "id": "700", "channel_id": LOST_CHANNEL, "author": {"id": "99"},
        "components": [{"type": 1, "components": [off]}],
    }]);
    answer(&answers, LOST_CHANNEL, ScriptedResponse::json(200, history));
    answers.lock().unwrap().remove("700");
    for _ in 0..30 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), 1, "no second edit");
    assert_eq!(pages_of(&mock).len(), 2, "one more look");
    fixture.close().await;
}

#[tokio::test]
async fn a_closing_edit_that_took_effect_despite_a_503_is_not_repeated() {
    a_closing_edit_that_took_effect_is_not_repeated(1211, ScriptedResponse::status(503)).await;
}

#[tokio::test]
async fn a_closing_edit_that_took_effect_without_an_answer_is_not_repeated() {
    let accepted = ScriptedResponse::json(200, json!({"id": "700"}));
    a_closing_edit_that_took_effect_is_not_repeated(1216, accepted.truncated_body()).await;
}

/// Discord never accepts the closing edit of one message. The bot tries it less
/// and less often, and another lost message is still turned off.
async fn a_closing_edit_that_always_fails_is_tried_less_often(id: u64, response: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    open_and_lost(&fixture, &mock, &answers, id).await;
    answer(&answers, "700", response);
    let job = production(pool, &mock);
    for _ in 0..45 {
        let _ = job.refresh(GUILD).await;
    }
    let edits = edits_of(&mock, "700");
    assert!((5..=10).contains(&edits), "{edits} edits in 45 rounds");
    let other = create_giveaway(pool, &mock, id + 3, "Other", 90, 1).await;
    place(pool, &other, CHANNEL, "pending", 90 * MINUTE).await;
    staff(pool, &mock, id + 4, "cancel", &other).await;
    answer(&answers, CHANNEL, history_with(CHANNEL, "710", &other));
    for _ in 0..30 {
        let _ = job.refresh(GUILD).await;
    }
    assert_eq!(edits_of(&mock, "710"), 1, "the other message");
    fixture.close().await;
}

#[tokio::test]
async fn a_closing_edit_that_always_gets_503_is_tried_less_often() {
    let refused = ScriptedResponse::status(503);
    a_closing_edit_that_always_fails_is_tried_less_often(1221, refused).await;
}

#[tokio::test]
async fn a_closing_edit_that_never_gets_an_answer_is_tried_less_often() {
    let cut = ScriptedResponse::json(200, json!({"id": "700"})).truncated_body();
    a_closing_edit_that_always_fails_is_tried_less_often(1226, cut).await;
}

/// Discord accepts no closing edit at all. Three lost messages then do not make the
/// tries three times as frequent.
#[tokio::test]
async fn closing_edits_that_all_fail_share_one_pause() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let messages = ["750", "751", "752"];
    for (id, message) in (1371..).step_by(2).zip(messages) {
        let lost = create_giveaway(pool, &mock, id, message, 90, 1).await;
        let channel = format!("1550102030405070{message}");
        place(pool, &lost, &channel, "pending", 90 * MINUTE).await;
        staff(pool, &mock, id + 1, "cancel", &lost).await;
        answer(&answers, &channel, history_with(&channel, message, &lost));
        answer(&answers, message, ScriptedResponse::status(503));
    }
    let job = production(pool, &mock);
    for _ in 0..45 {
        let _ = job.refresh(GUILD).await;
    }
    let edits: usize = messages
        .map(|message| edits_of(&mock, message))
        .iter()
        .sum();
    assert!((12..=18).contains(&edits), "{edits} edits in 45 rounds");
    fixture.close().await;
}

/// A new member clicks on `giveaway`, is entered and is told so.
async fn a_click_counts(pool: &Pool<Postgres>, mock: &MockRest, member: u64, giveaway: &str) {
    let told = || {
        let requests = mock.requests().into_iter();
        let replies = requests.filter(|request| request.path.contains("/webhooks/"));
        replies
            .filter(|reply| String::from_utf8_lossy(&reply.body).contains("You entered"))
            .count()
    };
    let (entered, replies) = (entries(pool, giveaway).await, told());
    let clicks = clicks(pool, production_executor(pool, mock));
    let click = button(member, &member.to_string(), &format!("gw:{giveaway}"));
    let handled = clicks.handle(&click).await;
    assert!(matches!(handled, Ok(true)), "click {member}: {handled:?}");
    assert_eq!(entries(pool, giveaway).await, entered + 1, "click {member}");
    assert_eq!(told(), replies + 1, "reply to click {member}");
}

/// Discord answers the closing edit late, in part or not at all, or the job is cut
/// off while it waits. Then nobody knows whether the edit worked. A member who
/// clicks during it and one who clicks right after it still get in, and the next
/// countdown edit still goes out. When Discord answers again, the button is turned
/// off once.
async fn a_closing_edit_costs_no_click(id: u64, response: ScriptedResponse, cut_off: bool) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, _] = open_and_lost(&fixture, &mock, &answers, id).await;
    answer(&answers, "700", response);
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/700").await;
    if cut_off {
        round.abort();
    }
    let member = 1_550_102_030_405_062_000 + id;
    a_click_counts(pool, &mock, member, &open).await;
    assert!(!matches!(round.await, Ok(Ok(()))), "no success");
    a_click_counts(pool, &mock, member + 1, &open).await;

    let due = create_giveaway(pool, &mock, id + 3, "Due", 90, 1).await;
    place(pool, &due, CHANNEL, "710", 50 * MINUTE).await;
    let job = production(pool, &mock);
    assert!(job.refresh(GUILD).await.is_ok(), "the countdown edit");
    assert_eq!(edits_of(&mock, "710"), 1, "the countdown edit");
    assert_eq!(edits_of(&mock, "700"), 1, "one closing edit so far");

    answers.lock().unwrap().remove("700");
    for _ in 0..5 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), 2, "turned off, and then left alone");
    fixture.close().await;
}

#[tokio::test]
async fn a_closing_edit_that_gets_503_after_3_seconds_costs_no_click() {
    let late = ScriptedResponse::status(503).delayed(2 * SLOW);
    a_closing_edit_costs_no_click(1251, late, false).await;
}

#[tokio::test]
async fn a_closing_edit_that_gets_503_after_4_5_seconds_costs_no_click() {
    let late = ScriptedResponse::status(503).delayed(3 * SLOW);
    a_closing_edit_costs_no_click(1261, late, false).await;
}

#[tokio::test]
async fn a_closing_edit_without_an_answer_costs_no_click() {
    let silent = ScriptedResponse::status(503).delayed(NEVER);
    a_closing_edit_costs_no_click(1271, silent, false).await;
}

#[tokio::test]
async fn a_closing_edit_whose_answer_stops_after_the_headers_costs_no_click() {
    let accepted = ScriptedResponse::json(200, json!({"id": "700"}));
    a_closing_edit_costs_no_click(1281, accepted.delayed_body(NEVER), false).await;
}

#[tokio::test]
async fn a_closing_edit_whose_answer_is_cut_short_costs_no_click() {
    let accepted = ScriptedResponse::json(200, json!({"id": "700"}));
    a_closing_edit_costs_no_click(1291, accepted.truncated_body(), false).await;
}

#[tokio::test]
async fn a_closing_edit_that_the_job_cuts_off_costs_no_click() {
    let silent = ScriptedResponse::status(503).delayed(NEVER);
    a_closing_edit_costs_no_click(1301, silent, true).await;
}

/// The job is cut off while its closing edit waits for a 429. The limit counts all the
/// same.
#[tokio::test]
async fn a_429_counts_after_the_job_was_cut_off() {
    let Some(fixture) = pool().await else {
        return;
    };
    let turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, 1511).await;
    // The rate guard of the process remembers this message's limit for all tests.
    let history = history_with(LOST_CHANNEL, "1511", &lost);
    answer(&answers, LOST_CHANNEL, history);
    let limited = ScriptedResponse::rate_limited(30.0, "30");
    let late = std::time::Duration::from_millis(500);
    answer(&answers, "1511", limited.delayed(late));
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/1511").await;
    round.abort();
    drop(turn);
    assert!(limit_is_saved(pool).await);
    fixture.close().await;
}

/// A lookup in the background has the send lane when the bot wants to send the
/// closing edit, and then a member clicks. The closing edit does not go before the
/// click. It comes in a later round.
#[tokio::test]
async fn a_closing_edit_does_not_queue_before_a_click() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, _] = open_and_lost(&fixture, &mock, &answers, 1311).await;
    answer(
        &answers,
        "700",
        ScriptedResponse::status(503).delayed(NEVER),
    );
    answer(
        &answers,
        "@me",
        ScriptedResponse::json(200, json!([])).delayed(SLOW),
    );
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    // The closing edit comes half a second after that page.
    let pause = std::time::Duration::from_millis(250);
    tokio::time::sleep(pause).await;
    let lookups = production_executor(pool, &mock);
    let lookup = tokio::spawn(async move { lookups.servers().await });
    sent(&mock, "/guilds").await;
    tokio::time::sleep(2 * pause).await;
    a_click_counts(pool, &mock, 1_550_102_030_405_063_311, &open).await;
    assert!(lookup.await.unwrap().is_ok(), "the lookup");
    let _ = round.await.unwrap();

    answers.lock().unwrap().remove("700");
    let before = edits_of(&mock, "700");
    let job = production(pool, &mock);
    for _ in 0..5 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), before + 1, "turned off once");
    fixture.close().await;
}

/// The closing edit fails, and the check before the next try gets an empty history. That
/// does not say that the button is off, so a later round turns it off.
#[tokio::test]
async fn an_unclear_check_does_not_leave_a_button_on() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, 1711).await;
    answer(&answers, "700", ScriptedResponse::status(503));
    let job = production(pool, &mock);
    assert!(job.refresh(GUILD).await.is_err(), "the edit fails");
    answers.lock().unwrap().remove("700");
    let empty = ScriptedResponse::json(200, json!([]));
    answer(&answers, LOST_CHANNEL, empty);
    let history = history_with(LOST_CHANNEL, "700", &lost);
    answer(&answers, LATER, history);
    let before = edits_of(&mock, "700");
    for _ in 0..6 {
        let _ = job.refresh(GUILD).await;
    }
    assert_eq!(edits_of(&mock, "700"), before + 1, "turned off once");
    fixture.close().await;
}

/// While the closing edit waits for its answer, another worker takes the send lane.
/// The end of the edit does not take it away from that worker.
#[tokio::test]
async fn a_closing_edit_gives_back_no_reservation_of_another_worker() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    open_and_lost(&fixture, &mock, &answers, 1321).await;
    answer(
        &answers,
        "700",
        ScriptedResponse::status(503).delayed(NEVER),
    );
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/700").await;
    let other = PgSendAdmission::new(pool.clone(), "mock-token").unwrap();
    let reservation = other.admit().await.expect("the lane");
    assert!(round.await.unwrap().is_err());
    assert!(lane_is_taken(pool).await, "still the other worker's");
    reservation
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .expect("still its own");
    assert!(!lane_is_taken(pool).await);
    fixture.close().await;
}

/// Only the closing edit of a lost message gives the lane back without an answer.
/// After a countdown edit without one, the lane stays taken as before.
#[tokio::test]
async fn a_countdown_edit_without_an_answer_still_keeps_the_lane() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let due = create_giveaway(pool, &mock, 1331, "Due", 90, 1).await;
    place(pool, &due, CHANNEL, "730", 50 * MINUTE).await;
    let accepted = ScriptedResponse::json(200, json!({"id": "730"}));
    answer(&answers, "730", accepted.truncated_body());
    assert!(production(pool, &mock).refresh(GUILD).await.is_err());
    assert_eq!(edits_of(&mock, "730"), 1);
    assert!(lane_is_taken(pool).await);
    fixture.close().await;
}

/// A 429 is a limit for the whole bot, also when only the closing edit gets it.
/// So no other call goes out until the limit ends.
async fn a_closing_edit_with_a_429_holds_every_call_back(id: u64, response: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    // The rate guard of the process remembers this message's limit for all tests.
    let message = id.to_string();
    let history = history_with(LOST_CHANNEL, &message, &lost);
    answer(&answers, LOST_CHANNEL, history);
    answer(&answers, &message, response);
    let job = production(fixture.pool(), &mock);
    while edits_of(&mock, &message) == 0 {
        let _ = job.refresh(GUILD).await;
    }
    let sent = mock.requests().len();
    let other = production_executor(fixture.pool(), &mock);
    let path = format!("/channels/{CHANNEL}/messages?limit=1");
    assert!(other
        .get_json_strict(&path, two_bot_discord::LanePolicy::FailFast)
        .await
        .is_err());
    assert_eq!(mock.requests().len(), sent, "refused before it is sent");
    assert!(
        !lane_is_taken(fixture.pool()).await,
        "a limit, no lost call"
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_closing_edit_that_gets_429_holds_every_call_back() {
    let limited = ScriptedResponse::rate_limited(30.0, "30");
    a_closing_edit_with_a_429_holds_every_call_back(1241, limited).await;
}

#[tokio::test]
async fn a_closing_edit_that_gets_429_without_a_body_holds_every_call_back() {
    let limited = || ScriptedResponse::rate_limited(30.0, "30");
    let (cut, stopped) = (limited().truncated_body(), limited().delayed_body(NEVER));
    tokio::join!(
        a_closing_edit_with_a_429_holds_every_call_back(1341, cut),
        a_closing_edit_with_a_429_holds_every_call_back(1351, stopped),
    );
}

/// Without a time in its answer, nobody knows when the limit ends.
#[tokio::test]
async fn a_closing_edit_that_gets_429_without_a_time_holds_every_call_back() {
    let limited = ScriptedResponse::json(429, json!({"retry_after": 30.0}));
    a_closing_edit_with_a_429_holds_every_call_back(1361, limited.truncated_body()).await;
}

async fn lane_is_taken(pool: &Pool<Postgres>) -> bool {
    sqlx::query_scalar("SELECT coalesce(bool_or(in_flight), FALSE) FROM discord_send_admission")
        .fetch_one(pool)
        .await
        .expect("read the lane")
}

/// Whether other workers are held back within a second.
async fn limit_is_saved(pool: &Pool<Postgres>) -> bool {
    for _ in 0..100 {
        let saved = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM discord_send_admission
             WHERE hold_until_ms > extract(epoch FROM clock_timestamp()) * 1000)",
        );
        if saved.fetch_one(pool).await.expect("read the limit") {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// The two calls that a search for a lost message makes in its channel. Each has the
/// key of its answer and its path.
type Call = (&'static str, &'static str);
const READ: Call = (LOST_CHANNEL, "/messages?");
const EDIT: Call = ("700", "/messages/700");

/// Discord gives no answer to `call`. When it gets that call, `members` click at once,
/// and Discord takes `ms` to accept each click. That is in time without the call, so it
/// is in time with it. All get in with one callback each. The next click gets in too,
/// and when Discord answers again, the button is turned off.
async fn clicks_during_a_silent_call_count(id: u64, call: Call, members: u64, ms: u64) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    answer(
        &answers,
        call.0,
        ScriptedResponse::status(503).delayed(NEVER),
    );
    let slow = std::time::Duration::from_millis(ms);
    answer(&answers, CLICK, ScriptedResponse::status(204).delayed(slow));
    let job = production(pool, &mock);
    let round = tokio::spawn(async move {
        let result = job.refresh(GUILD).await;
        (result, tokio::time::Instant::now())
    });
    sent(&mock, call.1).await;
    let (began, before) = (tokio::time::Instant::now(), mock.requests().len());
    let mut all = tokio::task::JoinSet::new();
    for member in (1_550_102_030_405_064_000 + 10 * id..).take(members as usize) {
        let clicks = clicks(pool, production_executor(pool, &mock));
        let click = button(member, &member.to_string(), &format!("gw:{open}"));
        all.spawn(async move { clicks.handle(&click).await });
    }
    all.join_all().await;
    assert_eq!(entries(pool, &open).await, members as i64, "every click");
    let requests = mock.requests();
    let callbacks = requests[before..]
        .iter()
        .filter(|request| request.path.ends_with("/callback"));
    assert_eq!(callbacks.count(), members as usize, "one callback each");
    let (result, ended) = round.await.unwrap();
    assert!(result.is_err(), "the job reports the call");
    // Four 2 s search calls (each bounded by +1 s settlement grace) and three
    // 500 ms pauses finish in 9.5 s (13.5 s worst case), within the 15 s round
    // interval. Keep CI headroom above 3 s while staying below the 5 s
    // moderation/body timeout.
    let limit = std::time::Duration::from_millis(4_500);
    let elapsed = ended.saturating_duration_since(began);
    assert!(
        elapsed < limit,
        "the job gives up in time: {elapsed:?} (total {:?})",
        began.elapsed()
    );
    let later = 1_550_102_030_405_064_009 + 10 * id;
    a_click_counts(pool, &mock, later, &open).await;

    answers.lock().unwrap().remove("700");
    let history = history_with(LOST_CHANNEL, "700", &lost);
    answer(&answers, LOST_CHANNEL, history);
    let (job, edits) = (production(pool, &mock), edits_of(&mock, "700"));
    for _ in 0..5 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), edits + 1, "turned off once");
    fixture.close().await;
}

#[tokio::test]
async fn a_slow_click_during_a_silent_closing_edit_counts() {
    clicks_during_a_silent_call_count(1401, EDIT, 1, 600).await;
}

#[tokio::test]
async fn three_clicks_during_a_silent_closing_edit_count() {
    clicks_during_a_silent_call_count(1411, EDIT, 3, 400).await;
}

#[tokio::test]
async fn a_slow_click_during_a_silent_read_counts() {
    clicks_during_a_silent_call_count(1421, READ, 1, 600).await;
}

#[tokio::test]
async fn three_clicks_during_a_silent_read_count() {
    clicks_during_a_silent_call_count(1431, READ, 3, 400).await;
}

/// Nothing of it runs any more after `shutdown_background`.
fn worker() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("worker")
}

/// The worker dies while `call` waits for its answer.
/// The next click still gets in, and a new worker turns the button off.
async fn a_click_after_a_worker_died_counts(id: u64, call: Call) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    answer(
        &answers,
        call.0,
        ScriptedResponse::status(503).delayed(NEVER),
    );
    let worker = worker();
    let job = {
        let _inside = worker.enter();
        let options = pool.connect_options().as_ref().clone();
        production(&PgPoolOptions::new().connect_lazy_with(options), &mock)
    };
    worker.spawn(async move { job.refresh(GUILD).await });
    sent(&mock, call.1).await;
    worker.shutdown_background();
    let member = 1_550_102_030_405_065_000 + id;
    a_click_counts(pool, &mock, member, &open).await;

    answers.lock().unwrap().remove("700");
    let history = history_with(LOST_CHANNEL, "700", &lost);
    answer(&answers, LOST_CHANNEL, history);
    let (job, edits) = (production(pool, &mock), edits_of(&mock, "700"));
    for _ in 0..5 {
        assert!(job.refresh(GUILD).await.is_ok());
    }
    assert_eq!(edits_of(&mock, "700"), edits + 1, "turned off once");
    fixture.close().await;
}

#[tokio::test]
async fn a_worker_that_dies_during_a_closing_edit_costs_no_click() {
    a_click_after_a_worker_died_counts(1441, EDIT).await;
}

#[tokio::test]
async fn a_worker_that_dies_during_a_read_costs_no_click() {
    a_click_after_a_worker_died_counts(1451, READ).await;
}

#[derive(Clone, Copy)]
enum Stop {
    WorkerDies,
    JobIsCutOff,
}

/// The job ends right after the database has done one of its statements about the send
/// lane, so the call that it asked for is not sent yet. It does not matter which
/// statement that is, the next click counts. A new worker then turns the button off.
async fn a_click_after_any_admission_counts(first: u64, stop: Stop) {
    let _turn = TURN.lock().await;
    let mut ended_before = BTreeSet::new();
    for nth in 1.. {
        // The process remembers its search for each giveaway.
        let id = first + 10 * nth as u64;
        let Some(fixture) = pool().await else {
            return;
        };
        let (pool, answers) = (fixture.pool(), Answers::default());
        let mock = start_answers(&answers, None).await;
        let [open, _] = open_and_lost(&fixture, &mock, &answers, id).await;
        let relay = LaneRelay::start(&pool.connect_options(), nth).await;
        let worker = worker();
        let job = {
            let _inside = worker.enter();
            production(
                &PgPoolOptions::new().connect_lazy_with(relay.options()),
                &mock,
            )
        };
        let mut round = worker.spawn(async move { job.refresh(GUILD).await });
        let whole = tokio::select! {
            () = relay.reached() => None,
            whole = &mut round => Some(whole),
        };
        let read = mock.requests().iter().any(|r| r.path.contains(READ.1));
        let edited = edits_of(&mock, "700");
        if let Some(whole) = whole {
            assert_eq!(edited, 1, "{nth}: {whole:?}");
            worker.shutdown_background();
            fixture.close().await;
            break;
        }
        assert_eq!(edited, 0, "statement {nth} comes before the edit");
        ended_before.insert(if read { "edit" } else { "read" });
        let mut spare = None;
        match stop {
            Stop::WorkerDies => worker.shutdown_background(),
            Stop::JobIsCutOff => {
                round.abort();
                relay.go_on();
                spare = Some(worker);
            }
        }
        let member = 1_550_102_030_405_066_000 + id;
        a_click_counts(pool, &mock, member, &open).await;
        if let Some(worker) = spare {
            worker.shutdown_background();
        } else {
            let job = production(pool, &mock);
            for _ in 0..5 {
                assert!(job.refresh(GUILD).await.is_ok());
            }
            assert_eq!(edits_of(&mock, "700"), 1, "turned off once");
        }
        fixture.close().await;
    }
    assert_eq!(ended_before, BTreeSet::from(["edit", "read"]));
}

#[tokio::test]
async fn a_worker_that_dies_before_its_call_goes_out_costs_no_click() {
    a_click_after_any_admission_counts(2000, Stop::WorkerDies).await;
}

#[tokio::test]
async fn a_job_that_is_cut_off_before_its_call_goes_out_costs_no_click() {
    a_click_after_any_admission_counts(3000, Stop::JobIsCutOff).await;
}

/// Another worker has the send lane when Discord answers `call` with 429. The limit
/// does not take the lane away from that worker, and it holds every call back after it.
async fn a_429_counts_while_another_worker_has_the_lane(id: u64, call: Call) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    // The rate guard of the process remembers these routes' limits for all tests.
    let (channel, message) = (format!("155010203040508{id}"), id.to_string());
    place(pool, &lost, &channel, "pending", 90 * MINUTE).await;
    answer(&answers, &channel, history_with(&channel, &message, &lost));
    let (key, path) = match call {
        READ => (&channel, format!("/{channel}/messages?")),
        _ => (&message, format!("/messages/{message}")),
    };
    let limited = ScriptedResponse::rate_limited(30.0, "30").delayed(SLOW);
    answer(&answers, key, limited);
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, &path).await;
    let other = PgSendAdmission::new(pool.clone(), "mock-token").unwrap();
    let reservation = other.admit().await.expect("the lane");
    assert!(round.await.unwrap().is_err(), "the job reports the limit");
    assert!(lane_is_taken(pool).await, "still the other worker's");
    reservation
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .expect("still its own");
    assert!(!lane_is_taken(pool).await);
    assert!(other.admit().await.is_err(), "the limit holds");
    fixture.close().await;
}

#[tokio::test]
async fn a_closing_edit_that_gets_429_next_to_another_worker_holds_every_call_back() {
    a_429_counts_while_another_worker_has_the_lane(1461, EDIT).await;
}

#[tokio::test]
async fn a_read_that_gets_429_next_to_another_worker_holds_every_call_back() {
    a_429_counts_while_another_worker_has_the_lane(1471, READ).await;
}

/// What the bot logs in the thread of a test.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(line)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start(&self) -> tracing::subscriber::DefaultGuard {
        let log = self.clone();
        let lines = tracing_subscriber::fmt().with_ansi(false);
        tracing::subscriber::set_default(lines.with_writer(move || log.clone()).finish())
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).expect("text")
    }
}

/// Discord answers `call` with a limit of four seconds, and the database refuses to save
/// a limit for the first `refusals` times. A member clicks at once. The callback does not
/// go out before the limit ends, also with another executor of the process. When the
/// database accepts the limit, other workers are held back too. After the limit clicks
/// count again.
async fn a_limit_that_the_database_refuses_counts(id: u64, call: Call, refusals: u32) {
    let Some(fixture) = pool().await else {
        return;
    };
    let turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    // The rate guard of the process remembers these routes' limits for all tests.
    let (channel, message) = (format!("155010203040508{id}"), id.to_string());
    place(pool, &lost, &channel, "pending", 90 * MINUTE).await;
    answer(&answers, &channel, history_with(&channel, &message, &lost));
    let key = if call == READ { &channel } else { &message };
    answer(&answers, key, ScriptedResponse::rate_limited(4.0, "4"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SEQUENCE limits;
         CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF nextval('limits') <= {refusals} THEN RAISE EXCEPTION 'refused'; END IF;
           RETURN NEW; END $$;
         CREATE TRIGGER refuse BEFORE INSERT OR UPDATE ON discord_send_admission
           FOR EACH ROW WHEN (NEW.hold_until_ms > extract(epoch FROM clock_timestamp()) * 1000)
           EXECUTE FUNCTION refuse()"
    )))
    .execute(pool)
    .await
    .expect("refuse limits");
    let log = Log::default();
    let logging = log.start();
    let job = production(pool, &mock);
    assert!(job.refresh(GUILD).await.is_err(), "the job reports it");
    let limited = tokio::time::Instant::now();
    drop(turn);
    let before = mock.requests().len();
    let early = 1_550_102_030_405_067_000 + id;
    let click = button(early, &early.to_string(), &format!("gw:{open}"));
    let clicks = clicks(pool, production_executor(pool, &mock));
    let (saved, _) = tokio::join!(limit_is_saved(pool), clicks.handle(&click));
    assert_eq!(mock.requests().len(), before, "nothing during the limit");
    assert_eq!(entries(pool, &open).await, 0);
    assert_eq!(saved, refusals < u32::MAX, "seen by other workers");
    assert!(!lane_is_taken(pool).await);
    assert!(!log.text().contains("lane held"), "{}", log.text());
    drop(logging);
    let refused: i64 = sqlx::query_scalar("SELECT last_value FROM limits WHERE is_called")
        .fetch_one(pool)
        .await
        .expect("the database refused a limit");
    assert!(refused > i64::from(refusals.min(5)), "{refused} tries");

    tokio::time::sleep_until(limited + std::time::Duration::from_secs(4)).await;
    a_click_counts(pool, &mock, early + 1, &open).await;
    fixture.close().await;
}

#[tokio::test]
async fn a_limit_of_a_read_counts_after_the_database_refused_it_once() {
    a_limit_that_the_database_refuses_counts(1541, READ, 1).await;
}

#[tokio::test]
async fn a_limit_of_a_closing_edit_counts_after_the_database_refused_it_five_times() {
    a_limit_that_the_database_refuses_counts(1551, EDIT, 5).await;
}

#[tokio::test]
async fn a_limit_that_the_database_always_refuses_counts_in_this_process() {
    a_limit_that_the_database_refuses_counts(1561, EDIT, u32::MAX).await;
}

/// Discord answers the closing edit with 429, and the rest of the answer does not come.
/// The limit counts from its headers on, also if only the missing part has its length.
async fn a_429_counts_before_its_body_arrives(id: u64, limited: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    let message = id.to_string();
    let history = history_with(LOST_CHANNEL, &message, &lost);
    answer(&answers, LOST_CHANNEL, history);
    answer(&answers, &message, limited.delayed_body(NEVER));
    let job = production(pool, &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, &format!("/messages/{message}")).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let before = mock.requests().len();
    let member = 1_550_102_030_405_068_000 + id;
    let click = button(member, &member.to_string(), &format!("gw:{open}"));
    let _ = clicks(pool, production_executor(pool, &mock))
        .handle(&click)
        .await;
    assert_eq!(mock.requests().len(), before, "nothing during the limit");
    assert!(round.await.unwrap().is_err(), "the job reports the limit");
    fixture.close().await;
}

#[tokio::test]
async fn a_429_counts_before_its_body_arrives_with_a_time_in_the_headers() {
    a_429_counts_before_its_body_arrives(1571, ScriptedResponse::rate_limited(30.0, "30")).await;
}

#[tokio::test]
async fn a_429_counts_before_its_body_arrives_without_a_time_in_the_headers() {
    let limited = ScriptedResponse::json(429, json!({"retry_after": 30.0}));
    a_429_counts_before_its_body_arrives(1581, limited).await;
}

/// Another worker has the send lane, or a limit is in force. The search then sends
/// nothing, neither its read nor its closing edit.
#[tokio::test]
async fn a_search_sends_nothing_while_the_lane_is_not_free() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    let [_, lost] = open_and_lost(&fixture, &mock, &answers, 1481).await;
    let job = production(pool, &mock);
    let lane = PgSendAdmission::new(pool.clone(), "mock-token").unwrap();
    let busy = async |what: &str| {
        let sent = mock.requests().len();
        let reservation = lane.admit().await.expect("the lane");
        assert!(job.refresh(GUILD).await.is_err(), "{what}: lane taken");
        let limit = two_bot_core::send_admission::SendCooldown::FiniteMs(1_500);
        reservation
            .finish(two_bot_core::send_admission::LaneOutcome::Refused(Some(
                limit,
            )))
            .await
            .expect("its own");
        assert!(job.refresh(GUILD).await.is_err(), "{what}: limit");
        assert_eq!(mock.requests().len(), sent, "{what}: nothing sent");
        tokio::time::sleep(SLOW).await;
    };
    busy("read").await;
    // The next round reads. The lane is taken again before that round's edit.
    let round = async {
        sent(&mock, READ.1).await;
        loop {
            if let Ok(reservation) = lane.admit().await {
                break reservation;
            }
        }
    };
    let (refused, reservation) = tokio::join!(job.refresh(GUILD), round);
    assert!(refused.is_err(), "edit: lane taken");
    assert_eq!(edits_of(&mock, "700"), 0, "edit: nothing sent");
    reservation
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .expect("its own");
    busy("edit").await;
    assert_eq!(edits_of(&mock, "700"), 0, "edit: nothing sent");
    assert!(job.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "700"), 1, "{lost} is turned off");
    fixture.close().await;
}

/// The database cannot say whether the lane is free, so nothing is sent.
#[tokio::test]
async fn a_search_call_that_the_database_does_not_admit_is_not_sent() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (pool, answers) = (fixture.pool(), Answers::default());
    let mock = start_answers(&answers, None).await;
    open_and_lost(&fixture, &mock, &answers, 1491).await;
    sqlx::raw_sql("ALTER TABLE discord_send_admission RENAME TO gone")
        .execute(pool)
        .await
        .expect("take the lane away");
    let sent = mock.requests().len();
    assert!(production(pool, &mock).refresh(GUILD).await.is_err());
    assert_eq!(mock.requests().len(), sent, "nothing sent");
    fixture.close().await;
}

const WORKER_DATABASE: &str = "GIVEAWAY_PINS_WORKER_DATABASE";
const WORKER_DISCORD: &str = "GIVEAWAY_PINS_WORKER_DISCORD";

/// One round of the job in a process of its own. Only [`round_of_a_worker`] runs it.
#[tokio::test]
async fn a_worker() {
    let (Ok(database), Ok(discord)) = (
        std::env::var(WORKER_DATABASE),
        std::env::var(WORKER_DISCORD),
    ) else {
        return;
    };
    let url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
    let options = two_bot_core::database_tls::connect_options(
        &url,
        two_bot_core::database_tls::TlsPolicy::LocalOnly,
    )
    .unwrap();
    let pool = PgPoolOptions::new().connect_lazy_with(options.database(&database));
    let lane = PgSendAdmission::new(pool.clone(), "mock-token").unwrap();
    let token = "mock-token".to_owned();
    let rest = ActionExecutor::with_admission(token, Some(discord), Arc::new(lane)).unwrap();
    let _ = GiveawayRuntime::new(pool, rest).refresh(GUILD).await;
}

fn round_of_a_worker(pool: &Pool<Postgres>, mock: &MockRest) -> tokio::process::Child {
    tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["a_worker", "--exact"])
        .env(
            WORKER_DATABASE,
            pool.connect_options().get_database().unwrap(),
        )
        .env(WORKER_DISCORD, mock.origin())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("start a worker")
}

#[derive(Clone, Copy, Debug)]
enum Second {
    /// Both workers search at the same time.
    AtOnce,
    /// The second one starts when the round of the first one is over.
    Next,
    /// The first one gets SIGKILL while Discord has its read, then the second starts.
    AfterAKill,
}

/// Discord allows one read of a channel in six seconds here, whoever sends it. Its
/// refusal of another one keeps the clicks of every worker waiting. So a second worker
/// does not read what the first has just read, and the next click counts. If the first
/// one died, a later round turns the button off.
async fn a_channel_is_read_once(id: u64, second: Second, refused: Option<ScriptedResponse>) {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    sqlx::raw_sql(IN_REAL_TIME).execute(pool).await.unwrap();
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    let closes = refused.is_none();
    if let Some(refused) = refused {
        answer(&answers, LOST_CHANNEL, refused);
    }
    if let Second::AfterAKill = second {
        let silent = ScriptedResponse::status(503).delayed(NEVER);
        answer(&answers, LOST_CHANNEL, silent);
    }
    answer(&answers, LATER, ScriptedResponse::rate_limited(6.0, "6"));
    let mut first = round_of_a_worker(pool, &mock);
    match second {
        Second::AtOnce => {}
        Second::Next => assert!(first.wait().await.unwrap().success()),
        Second::AfterAKill => {
            sent(&mock, READ.1).await;
            first.kill().await.expect("SIGKILL");
        }
    }
    let mut next = round_of_a_worker(pool, &mock);
    assert!(next.wait().await.unwrap().success());
    first.wait().await.unwrap();
    let member = 1_550_102_030_405_067_000 + id;
    a_click_counts(pool, &mock, member, &open).await;
    assert_eq!(pages_of(&mock).len(), 1, "{second:?}: one read");

    if let Second::AfterAKill = second {
        assert_eq!(edits_of(&mock, "700"), 0, "not found yet");
        let history = history_with(LOST_CHANNEL, "700", &lost);
        answer(&answers, LOST_CHANNEL, history);
        sqlx::raw_sql(A_ROUND_LATER).execute(pool).await.unwrap();
        let mut later = round_of_a_worker(pool, &mock);
        assert!(later.wait().await.unwrap().success());
    }
    assert_eq!(
        edits_of(&mock, "700"),
        usize::from(closes),
        "turned off once"
    );
    fixture.close().await;
}

fn no_access() -> Option<ScriptedResponse> {
    let body = json!({"code": 50001, "message": "Missing Access"});
    Some(ScriptedResponse::json(403, body))
}

#[tokio::test]
async fn two_workers_that_search_at_once_cost_no_click() {
    a_channel_is_read_once(4001, Second::AtOnce, None).await;
    a_channel_is_read_once(4011, Second::AtOnce, no_access()).await;
}

#[tokio::test]
async fn a_worker_that_searches_after_another_costs_no_click() {
    a_channel_is_read_once(4021, Second::Next, None).await;
    a_channel_is_read_once(4031, Second::Next, no_access()).await;
}

#[tokio::test]
async fn a_worker_that_replaces_a_killed_one_costs_no_click() {
    a_channel_is_read_once(4041, Second::AfterAKill, None).await;
}

/// The closing edit of one lost message failed, so the bot reads it again before the next
/// try. Another lost message of the same channel is due in that round. The bot reads the
/// channel once per round, for one of them.
#[tokio::test]
async fn one_round_reads_a_channel_once() {
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    sqlx::raw_sql(IN_REAL_TIME).execute(pool).await.unwrap();
    let mock = start_answers(&answers, None).await;
    let never_sent = create_giveaway(pool, &mock, 4071, "Never sent", 90, 1).await;
    place(pool, &never_sent, LOST_CHANNEL, "pending", 90 * MINUTE).await;
    open_and_lost(&fixture, &mock, &answers, 4072).await;
    staff(pool, &mock, 4075, "cancel", &never_sent).await;
    answer(&answers, "700", ScriptedResponse::status(503));
    let job = production(pool, &mock);
    let round = async |edits: usize| {
        let before = pages_of(&mock).len();
        let done = job.refresh(GUILD).await;
        assert_eq!(pages_of(&mock).len(), before + 1, "{done:?}");
        assert_eq!(edits_of(&mock, "700"), edits, "{done:?}");
        sqlx::raw_sql(A_ROUND_LATER).execute(pool).await.unwrap();
    };
    round(1).await;
    answers.lock().unwrap().remove("700");
    round(1).await;
    round(2).await;
    fixture.close().await;
}

/// A lost LFG post is in the channel of the lost giveaway message. The two jobs of one
/// bot read the channel one after the other, and not both within ten seconds. If the post
/// is over, it is closed at once, and its menu is turned off when its job may read.
async fn two_jobs_read_a_channel_in_turn(id: u64, giveaway_first: bool, over: bool) {
    const BOT: u64 = 99;
    let (starts_at, status) = if over {
        ("2026-01-02T00:00:00.000Z", LfgStatus::Closed)
    } else {
        ("2199-01-01T00:00:00.000Z", LfgStatus::Open)
    };
    let Some(fixture) = pool().await else {
        return;
    };
    let (pool, answers) = (fixture.pool(), Answers::default());
    sqlx::raw_sql(IN_REAL_TIME).execute(pool).await.unwrap();
    let mock = start_answers(&answers, None).await;
    let [open, lost] = open_and_lost(&fixture, &mock, &answers, id).await;
    let post = LfgPost {
        id: format!("lfg-{id}"),
        guild_id: GUILD.into(),
        channel_id: LOST_CHANNEL.into(),
        message_id: None,
        title: "Raid".into(),
        starts_at: starts_at.into(),
        status: LfgStatus::Open,
        created_by: MOD.into(),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        closed_at: None,
    };
    let roles = lfg::spec_roles(&post.id, &lfg::parse_role_spec("tank:Tank:2").unwrap());
    lfg_store::put_lfg(pool, &post, &roles, true).await.unwrap();
    let card = |message: &str, kind: u8, custom_id: String| {
        let control = json!({"type": kind, "custom_id": custom_id});
        json!({"id": message, "channel_id": LOST_CHANNEL, "author": {"id": BOT.to_string()},
            "components": [{"type": 1, "components": [control]}]})
    };
    let history = json!([
        card("700", 2, format!("gw:{lost}")),
        card("720", 3, lfg::lfg_custom_id(&post.id)),
    ]);
    let history = ScriptedResponse::json(200, history);
    answer(&answers, LOST_CHANNEL, history.clone());
    answer(&answers, LATER, ScriptedResponse::rate_limited(6.0, "6"));
    let rest = production_executor(pool, &mock);
    let (giveaways, posts) = (production(pool, &mock), LfgInteractions::new(pool.clone()));
    let sweep = async || {
        let now = time::OffsetDateTime::now_utc();
        posts.sweep_lifecycle(&rest, GUILD, BOT, now, 20).await
    };
    if giveaway_first {
        assert!(giveaways.refresh(GUILD).await.is_ok());
        assert!(sweep().await.is_ok());
    } else {
        assert!(sweep().await.is_ok());
        assert!(giveaways.refresh(GUILD).await.is_ok());
    }
    a_click_counts(pool, &mock, 1_550_102_030_405_067_000 + id, &open).await;
    assert_eq!(pages_of(&mock).len(), 1, "one read");
    let saved = lfg_store::get_lfg(pool, GUILD, &post.id).await.unwrap();
    assert_eq!(saved.unwrap().status, status);

    answer(&answers, LOST_CHANNEL, history);
    sqlx::raw_sql(A_ROUND_LATER).execute(pool).await.unwrap();
    if giveaway_first {
        assert!(sweep().await.is_ok());
    } else {
        assert!(giveaways.refresh(GUILD).await.is_ok());
    }
    let saved = lfg_store::get_lfg(pool, GUILD, &post.id).await.unwrap();
    let saved = saved.unwrap();
    assert_eq!(saved.message_id.as_deref(), Some("720"));
    assert_eq!(saved.status, status);
    let requests = mock.requests();
    let menu = requests.iter().rfind(|r| r.path.ends_with("/messages/720"));
    let menu: Value = serde_json::from_slice(&menu.expect("an edit").body).unwrap();
    assert_eq!(menu["components"] == json!([]), over, "the menu is off");
    assert_eq!(edits_of(&mock, "720"), 1, "one edit of the post");
    assert_eq!(edits_of(&mock, "700"), 1, "turned off once");
    fixture.close().await;
}

#[tokio::test]
async fn a_lost_lfg_post_in_the_same_channel_costs_no_click() {
    two_jobs_read_a_channel_in_turn(4051, true, false).await;
    two_jobs_read_a_channel_in_turn(4061, false, false).await;
}

#[tokio::test]
async fn a_lost_lfg_post_that_is_over_costs_no_click_and_loses_its_menu() {
    two_jobs_read_a_channel_in_turn(4081, true, true).await;
    two_jobs_read_a_channel_in_turn(4091, false, true).await;
}

/// Discord says with an accepted edit that the channel's limit is used up. The
/// next edit there is not sent before the limit ends, and the bot gives up on
/// it after five seconds. That edit is lost and ends the round. The next round, 15
/// seconds after this one began, still sends the last edit of the other giveaway.
#[tokio::test]
async fn a_limited_channel_costs_no_other_giveaway_its_last_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let (limited_channel, lost_channel) = ("1550102030405060804", "1550102030405060805");
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let limited = create_giveaway(fixture.pool(), &mock, 871, "Limited", 90, 1).await;
    let due = create_giveaway(fixture.pool(), &mock, 872, "Due", 90, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 873, "Lost", 90, 1).await;
    let mut used_up = ScriptedResponse::json(200, json!({"id": "871"}));
    for (name, value) in [
        ("bucket", "edits"),
        ("remaining", "0"),
        ("reset-after", "8"),
    ] {
        let header = (format!("x-ratelimit-{name}"), value.to_owned());
        used_up.headers.push(header);
    }
    answer(&answers, "871", used_up);
    let giveaways = production(fixture.pool(), &mock);
    place(fixture.pool(), &limited, limited_channel, "871", 50).await;
    assert!(giveaways.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "871"), 1, "this edit uses up the limit");

    place(fixture.pool(), &limited, limited_channel, "871", 20).await;
    place(fixture.pool(), &due, CHANNEL, "872", 28).await;
    place(fixture.pool(), &lost, lost_channel, "pending", 90 * MINUTE).await;
    let history = history_with(lost_channel, "873", &lost);
    answer(&answers, lost_channel, history);
    let failed = giveaways.refresh(GUILD).await;
    assert!(
        matches!(failed, Err(GiveawayJobError::Rest(_))),
        "the job reports the limited edit: {failed:?}"
    );
    assert_eq!(edits_of(&mock, "871"), 1, "nothing is sent into the limit");

    sqlx::query("UPDATE giveaways SET ends_at = ends_at - interval '10 seconds' WHERE id = $1")
        .bind(&due)
        .execute(fixture.pool())
        .await
        .expect("the rest of the 15 seconds");
    assert!(giveaways.refresh(GUILD).await.is_ok());
    assert_eq!(edits_of(&mock, "872"), 1, "last edit of the other giveaway");
    assert!(giveaways.refresh(GUILD).await.is_ok());
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "873", "the search goes on");
    assert_eq!(edits_of(&mock, "872"), 1);
    fixture.close().await;
}

/// The bot's supervisor treats the two differently.
#[tokio::test]
async fn a_database_failure_is_not_reported_as_a_discord_failure() {
    let Some(fixture) = pool().await else {
        return;
    };
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let refused = create_giveaway(fixture.pool(), &mock, 881, "Refused", 90, 1).await;
    let unsaved = create_giveaway(fixture.pool(), &mock, 882, "Unsaved", 90, 1).await;
    place(fixture.pool(), &refused, CHANNEL, "881", 40 * MINUTE).await;
    place(fixture.pool(), &unsaved, CHANNEL, "882", 50 * MINUTE).await;
    answer(&answers, "881", ScriptedResponse::status(503));
    sqlx::raw_sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'made-up database failure'; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON automation_audit_log FOR EACH ROW
             WHEN (NEW.action = 'giveaway.refresh' AND NEW.target_key = '882')
             EXECUTE FUNCTION refuse();",
    )
    .execute(fixture.pool())
    .await
    .expect("break the database for one giveaway");
    let giveaways = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let failed = giveaways.refresh(GUILD).await;
    assert!(
        matches!(failed, Err(GiveawayJobError::Rest(_))),
        "{failed:?}"
    );
    let failed = giveaways.refresh(GUILD).await;
    assert!(
        matches!(failed, Err(GiveawayJobError::Database(_))),
        "{failed:?}"
    );
    assert_eq!(edits_of(&mock, "881"), 1);
    fixture.close().await;
}

/// Discord refuses the first of four slow countdown edits, which ends the round, and a
/// member of another giveaway clicks meanwhile. Later rounds send every other edit once
/// and look for the lost message.
#[tokio::test]
async fn a_click_costs_no_healthy_giveaway_its_edit() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let lost_channel = "1550102030405060806";
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 971, "Open", 300, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 972, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, lost_channel, "pending", 90 * MINUTE).await;
    let history = history_with(lost_channel, "700", &lost);
    answer(&answers, lost_channel, history);
    let mut due = Vec::new();
    for (id, status) in [(973, 404), (974, 200), (975, 200), (976, 404)] {
        let message = id.to_string();
        let giveaway = create_giveaway(fixture.pool(), &mock, id, &message, 90, 1).await;
        let minutes = 30 + due.len() as i64;
        place(
            fixture.pool(),
            &giveaway,
            CHANNEL,
            &message,
            minutes * MINUTE,
        )
        .await;
        let reply = ScriptedResponse::json(status, json!({"id": message}));
        answer(&answers, &message, reply.delayed(SLOW));
        due.push(message);
    }
    let receipt = ScriptedResponse::status(204);
    let slow = std::time::Duration::from_millis(300);
    answer(&answers, CLICK, receipt.delayed(slow));
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/973").await;
    the_first_click_counts(fixture.pool(), &mock, 977, &open).await;
    assert!(round.await.unwrap().is_err(), "the job reports the refusal");

    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_err());
    assert!(job.refresh(GUILD).await.is_ok());
    for message in &due {
        assert_eq!(edits_of(&mock, message), 1, "edits of {message}");
    }
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "700", "the search goes on");
    assert_eq!(entries(fixture.pool(), &open).await, 1);
    fixture.close().await;
}

/// Two pages of 1.5 seconds each would keep a click out for longer than it
/// waits.
#[tokio::test]
async fn the_first_click_counts_between_two_pages_of_a_slow_search() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let open = create_giveaway(fixture.pool(), &mock, 961, "Open", 90, 1).await;
    let lost = create_giveaway(fixture.pool(), &mock, 962, "Lost", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70 * MINUTE).await;
    let page: Vec<Value> = (0..100)
        .map(|n| {
            json!({"id": common::fresh_message_id(n), "channel_id": CHANNEL,
                   "author": {"id": "55"}, "components": []})
        })
        .collect();
    let page = ScriptedResponse::json(200, json!(page));
    answer(&answers, CHANNEL, page.delayed(SLOW));
    let job = production(fixture.pool(), &mock);
    let search = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages?").await;
    let last_page = history_with(CHANNEL, "700", &lost);
    answer(&answers, CHANNEL, last_page.delayed(SLOW));
    the_first_click_counts(fixture.pool(), &mock, 963, &open).await;
    // The click also edits its giveaway's message. When that edit has the send
    // lane, the search goes on in the next round.
    let _ = search.await.unwrap();
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "700", "the search goes on");
    fixture.close().await;
}

/// Staff can stop a giveaway while a round works. The round must not show it as open
/// again.
#[tokio::test]
async fn a_round_shows_no_stopped_giveaway_as_open_again() {
    let Some(fixture) = pool().await else {
        return;
    };
    let _turn = TURN.lock().await;
    let answers = Answers::default();
    let mock = start_answers(&answers, None).await;
    let slow = create_giveaway(fixture.pool(), &mock, 951, "Slow", 90, 1).await;
    let cancelled = create_giveaway(fixture.pool(), &mock, 952, "Cancelled", 90, 1).await;
    let paused = create_giveaway(fixture.pool(), &mock, 953, "Paused", 90, 1).await;
    place(fixture.pool(), &slow, CHANNEL, "951", 30 * MINUTE).await;
    place(fixture.pool(), &cancelled, CHANNEL, "952", 40 * MINUTE).await;
    place(fixture.pool(), &paused, CHANNEL, "953", 50 * MINUTE).await;
    let reply = ScriptedResponse::json(200, json!({"id": "951"}));
    answer(
        &answers,
        "951",
        reply.delayed(std::time::Duration::from_secs(1)),
    );
    let job = production(fixture.pool(), &mock);
    let round = tokio::spawn(async move { job.refresh(GUILD).await });
    sent(&mock, "/messages/951").await;
    tokio::join!(
        staff(fixture.pool(), &mock, 954, "cancel", &cancelled),
        staff(fixture.pool(), &mock, 955, "pause", &paused),
    );
    let _ = round.await.unwrap();
    let job = production(fixture.pool(), &mock);
    assert!(job.refresh(GUILD).await.is_ok());
    let requests = mock.requests();
    for message in ["952", "953"] {
        let edits = |request: &&RestRequest| {
            request.method == "PATCH" && request.path.ends_with(&format!("/messages/{message}"))
        };
        let last = requests.iter().rfind(edits).expect("an edit");
        let card: Value = serde_json::from_slice(&last.body).unwrap();
        let off = &card["components"][0]["components"][0]["disabled"];
        assert_eq!(*off, true, "the button of {message}");
    }
    for (id, status) in [(&cancelled, "cancelled"), (&paused, "paused")] {
        assert_eq!(status_and_message(fixture.pool(), id).await.0, status);
    }
    fixture.close().await;
}
