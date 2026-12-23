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

#[allow(dead_code)]
mod common;

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::{Pool, Postgres, Row};
use twilight_model::application::interaction::Interaction;
use two_bot_core::{
    commands::PERM_MANAGE_GUILD, giveaway_store, send_admission::PgSendAdmission, ClassifierConfig,
    InteractionRouter, RouterGates,
};
use two_bot_discord::{
    giveaway::{GiveawayJobError, GiveawayRuntime},
    interactions::InteractionRuntime,
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const MOD: &str = "1550102030405060811";
const ALICE: &str = "1550102030405060821";
const BOB: &str = "1550102030405060822";
const CAROL: &str = "1550102030405060823";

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
    Some(Fixture { db })
}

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
        assert_eq!(count, if case == "outage" { 2 } else { 1 }, "{case}");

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

/// Discord with a history that the test sets, per channel. It accepts
/// everything else.
async fn start_histories(histories: Arc<Mutex<HashMap<String, ScriptedResponse>>>) -> MockRest {
    MockRest::with_responder(move |request: &RestRequest| {
        if request.path.contains("/interactions/") {
            return ScriptedResponse::status(204);
        }
        if request.path.ends_with("/users/@me") {
            return ScriptedResponse::json(200, json!({"id": "99", "bot": true}));
        }
        if request.path.contains("/members/") {
            return ScriptedResponse::json(200, json!({"user": {"id": ALICE}, "roles": []}));
        }
        let channel = request.path.split('/').nth(4).unwrap_or_default();
        match histories.lock().unwrap().get(channel) {
            Some(history) if request.method == "GET" => history.clone(),
            _ => ScriptedResponse::json(200, json!({"id": "99"})),
        }
    })
    .await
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

/// Give a giveaway its message and its deadline. `pending` is what a stop
/// before the save leaves behind.
async fn place(pool: &Pool<Postgres>, id: &str, channel: &str, message: &str, minutes: i64) {
    sqlx::query(
        "UPDATE giveaways SET channel_id = $3, message_id = $4,
                ends_at = now() + $5 * interval '1 minute',
                created_at = now() - interval '3 minutes'
          WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(id)
    .bind(channel)
    .bind(message)
    .bind(minutes)
    .execute(pool)
    .await
    .expect("place giveaway");
}

fn edits_of(mock: &MockRest, message: &str) -> usize {
    let path = format!("{}/{message}", channel_path());
    let requests = mock.requests();
    let edits = requests.iter().filter(|request| request.method == "PATCH");
    edits.filter(|request| request.path == path).count()
}

/// Every countdown edit has one durable try per bucket. A search for a lost
/// message must not use it up: not by failing first, and not by the rate limit
/// that it leaves on the send lane.
async fn a_failed_search_costs_no_countdown_edit(first: u64, failure: ScriptedResponse) {
    let Some(fixture) = pool().await else {
        return;
    };
    let histories = Arc::new(Mutex::new(HashMap::new()));
    let mock = start_histories(Arc::clone(&histories)).await;
    let lost = create_giveaway(fixture.pool(), &mock, first, "Lost", 90, 1).await;
    let due = create_giveaway(fixture.pool(), &mock, first + 1, "Due", 90, 1).await;
    let later = create_giveaway(fixture.pool(), &mock, first + 2, "Later", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 9).await;
    place(fixture.pool(), &due, CHANNEL, "750", 50).await;
    place(fixture.pool(), &later, CHANNEL, "760", 90).await;
    let created = mock.requests().len();
    histories.lock().unwrap().insert(CHANNEL.into(), failure);
    // The executor of production, send lane included, for every tick.
    let lane = PgSendAdmission::new(fixture.pool().clone(), "mock-token").unwrap();
    let rest = ActionExecutor::with_admission(
        "mock-token".to_owned(),
        Some(mock.origin()),
        Arc::new(lane),
    )
    .unwrap();
    let giveaways = GiveawayRuntime::new(fixture.pool().clone(), rest);

    let failed = giveaways.refresh(GUILD).await;
    assert!(
        matches!(failed, Err(GiveawayJobError::Rest(_))),
        "the job reports the failed search: {failed:?}"
    );
    assert_eq!(edits_of(&mock, "750"), 1, "edits of the healthy giveaway");
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "pending");

    // The next one comes due while a rate limit still holds the lane.
    place(fixture.pool(), &later, CHANNEL, "760", 50).await;
    let still = giveaways.refresh(GUILD).await;
    assert!(still.is_err(), "the outage goes on");
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let found = history_with(CHANNEL, "700", &lost);
    histories.lock().unwrap().insert(CHANNEL.into(), found);
    for _ in 0..3 {
        let after = giveaways.refresh(GUILD).await;
        assert!(after.is_ok(), "after the outage: {after:?}");
    }
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "700", "found after the outage");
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
    let mut limited = ScriptedResponse::json(429, json!({"retry_after": 1.0, "global": false}));
    limited.headers.push(("retry-after".into(), "1".into()));
    a_failed_search_costs_no_countdown_edit(811, limited).await;
}

/// A channel that never answers stays first in line by its deadline, but it
/// keeps no other lost message from being found.
#[tokio::test]
async fn a_broken_channel_keeps_no_other_lost_message_from_being_found() {
    let Some(fixture) = pool().await else {
        return;
    };
    let other = "1550102030405060803";
    let histories = Arc::new(Mutex::new(HashMap::new()));
    let mock = start_histories(Arc::clone(&histories)).await;
    let broken = create_giveaway(fixture.pool(), &mock, 821, "Broken", 90, 1).await;
    let found = create_giveaway(fixture.pool(), &mock, 822, "Found", 90, 1).await;
    place(fixture.pool(), &broken, CHANNEL, "pending", 70).await;
    place(fixture.pool(), &found, other, "pending", 80).await;
    histories.lock().unwrap().extend([
        (CHANNEL.to_owned(), ScriptedResponse::status(503)),
        (other.to_owned(), history_with(other, "710", &found)),
    ]);
    let giveaways = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let mut failures = 0;
    for _ in 0..3 {
        failures += usize::from(giveaways.refresh(GUILD).await.is_err());
    }
    assert_eq!(failures, 2, "the broken channel is tried again");
    let row = giveaway_row(fixture.pool(), &found).await;
    assert_eq!(row.message_id, "710");
    fixture.close().await;
}

/// A search can take seconds. Members must still be able to enter meanwhile.
#[tokio::test]
async fn a_slow_search_makes_no_member_wait() {
    let Some(fixture) = pool().await else {
        return;
    };
    let histories = Arc::new(Mutex::new(HashMap::new()));
    let mock = start_histories(Arc::clone(&histories)).await;
    let lost = create_giveaway(fixture.pool(), &mock, 831, "Lost", 90, 1).await;
    let open = create_giveaway(fixture.pool(), &mock, 832, "Open", 90, 1).await;
    place(fixture.pool(), &lost, CHANNEL, "pending", 70).await;
    let slow = history_with(CHANNEL, "700", &lost).delayed(std::time::Duration::from_secs(4));
    histories.lock().unwrap().insert(CHANNEL.into(), slow);
    let giveaways = GiveawayRuntime::new(fixture.pool().clone(), executor(&mock));
    let search = tokio::spawn(async move { giveaways.refresh(GUILD).await });
    let searching = |request: &RestRequest| {
        request.method == "GET" && request.path.starts_with(&channel_path())
    };
    while !mock.requests().iter().any(searching) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    enter(fixture.pool(), &mock, 833, ALICE, &open).await;
    assert!(!search.is_finished(), "the entry waited for the search");
    assert!(search.await.unwrap().is_ok());
    let row = giveaway_row(fixture.pool(), &lost).await;
    assert_eq!(row.message_id, "700");
    fixture.close().await;
}
