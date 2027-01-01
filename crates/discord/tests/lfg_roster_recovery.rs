#![cfg(feature = "db")]
//! What a member sees on an open LFG post when the bot stops between saving a
//! join, leave or staff edit and showing it. Four sweeps kill a real process at every
//! save and every Discord change (`support/crash.rs`). The other tests start
//! from the saved state such a kill leaves. The later tests cover members
//! who leave the server and the edge cases around freeing or renewing their
//! seats. Discord is always a fake.

use std::sync::{
    atomic::{AtomicU16, Ordering},
    Arc,
};

use serde_json::{json, Value};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use two_bot_core::{
    lfg::{self, LfgPost, LfgRole, LfgSelectAction, LfgStatus, SignupOutcome},
    lfg_store as store,
    send_admission::{PgSendAdmission, SendAdmission},
};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_discord::{
    lfg_interactions::{LfgInteractions, LfgRequest},
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
mod common;
#[allow(dead_code)]
#[path = "support/crash.rs"]
mod crash;

use common::{MockRest, RestRequest, ScriptedResponse};
use crash::{sweep, Discord, Lane, Outcome, Process, Work, BOT, TOKEN};

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const STAFF: &str = "1550102030405060811";
const MEMBER: &str = "1550102030405060821";
const POST: &str = "lfg-1550102030405060901";
const CARD: &str = "1550102030405060950";
const CLICK: u64 = 1_550_102_030_405_060_902;
const FUTURE: &str = "2199-01-01T00:00:00.000Z";
const JOINED: &str = "2026-12-22T00:00:00.000Z";
const NEW_TIME: &str = "2199-01-02T00:00:00.000Z";

static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../cutover/migrations");

fn roles() -> Vec<LfgRole> {
    lfg::spec_roles(POST, &lfg::parse_role_spec("tank:Tank:2").unwrap())
}

async fn seed_post(pool: &PgPool, card: Option<String>, created_at: String) {
    let post = LfgPost {
        id: POST.into(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: card,
        title: "Test raid".into(),
        starts_at: FUTURE.into(),
        status: LfgStatus::Open,
        created_by: STAFF.into(),
        created_at,
        closed_at: None,
    };
    store::put_lfg(pool, &post, &roles(), true).await.unwrap();
}

/// Save a join and nothing else, as a bot that stops right after the commit.
async fn save_join(pool: &PgPool) {
    let saved = store::signup_lfg(pool, GUILD, POST, "tank", MEMBER, JOINED).await;
    assert_eq!(saved.unwrap(), SignupOutcome::Joined);
}

fn join() -> LfgRequest {
    LfgRequest::Select(LfgSelectAction::Signup {
        post_id: POST.into(),
        role_key: "tank".into(),
    })
}

fn leave() -> LfgRequest {
    LfgRequest::Select(LfgSelectAction::Leave {
        post_id: POST.into(),
    })
}

fn retitle() -> LfgRequest {
    LfgRequest::Edit {
        post_id: POST.into(),
        title: Some("Renamed raid".into()),
        starts_at: None,
    }
}

fn reschedule() -> LfgRequest {
    LfgRequest::Edit {
        post_id: POST.into(),
        title: None,
        starts_at: Some(NEW_TIME.into()),
    }
}

fn add_seats() -> LfgRequest {
    LfgRequest::EditSeats {
        post_id: POST.into(),
        role_key: "tank".into(),
        seats: 3,
    }
}

/// What the post says about its start, as Discord shows it.
fn start_line(starts_at: &str) -> String {
    let format = &time::format_description::well_known::Rfc3339;
    let at = OffsetDateTime::parse(starts_at, format).unwrap();
    format!("Starts <t:{}:F>", at.unix_timestamp())
}

/// The executor production builds, send lane included.
fn governed(pool: &PgPool, discord: String) -> ActionExecutor {
    let lane = PgSendAdmission::new(pool.clone(), TOKEN).unwrap();
    ActionExecutor::with_admission(TOKEN.to_owned(), Some(discord), Arc::new(lane)).unwrap()
}

fn select(process: Process, request: LfgRequest) -> Work<'static, ()> {
    Box::pin(async move {
        let executor = governed(&process.pool, process.discord.clone());
        let bot = BOT.parse().unwrap();
        let _ = LfgInteractions::new(process.pool.clone())
            .execute(&executor, request, GUILD, MEMBER, CLICK, bot)
            .await;
    })
}

fn recover(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let executor = governed(&process.pool, process.discord.clone());
        let now = OffsetDateTime::now_utc();
        let _ = LfgInteractions::new(process.pool.clone())
            .sweep_lifecycle(&executor, GUILD, BOT.parse().unwrap(), now, 20)
            .await;
    })
}

/// `showing` is whether the member is on the post before the job.
async fn seed_shown(pool: &PgPool, discord: &Discord, showing: bool) {
    let content = if showing { MEMBER } else { "LFG: Test raid" };
    let card = discord.post(CHANNEL, content).to_string();
    seed_post(pool, Some(card), two_bot_core::now_iso()).await;
    if showing {
        save_join(pool).await;
        store::clear_lfg_close_refresh(pool, GUILD, POST)
            .await
            .unwrap();
    }
}

/// `joins` is whether the job adds the member or removes them.
async fn judge(pool: &PgPool, discord: &Discord, joins: bool) -> Outcome {
    let saved = !store::list_lfg_signups(pool, POST)
        .await
        .unwrap()
        .is_empty();
    let cards = discord.visible(CHANNEL);
    let [card] = cards.as_slice() else {
        return Outcome::Repeated;
    };
    let shown = card.content.contains(MEMBER);
    match (saved == joins, shown == saved) {
        (true, true) => Outcome::Once,
        (false, true) => Outcome::Unsaved,
        // Saved, but the post still shows the old list.
        (_, false) => Outcome::Stray,
    }
}

async fn seed_editable(pool: &PgPool, discord: &Discord) {
    let content = format!("{}\n**Tank** 0/2", start_line(FUTURE));
    let card = discord.post(CHANNEL, &content).to_string();
    seed_post(pool, Some(card), two_bot_core::now_iso()).await;
}

/// `changed` is whether the edit was saved, and `line` what the post must say.
fn judge_edit(discord: &Discord, changed: bool, line: &str) -> Outcome {
    let cards = discord.visible(CHANNEL);
    let [card] = cards.as_slice() else {
        return Outcome::Repeated;
    };
    match (changed, card.content.contains(line)) {
        (true, true) => Outcome::Once,
        (false, true) => Outcome::Unsaved,
        // Saved, but the post still shows the old value.
        (_, false) => Outcome::Stray,
    }
}

async fn judge_time(pool: &PgPool, discord: &Discord) -> Outcome {
    let post = store::get_lfg(pool, GUILD, POST).await.unwrap().unwrap();
    let line = start_line(&post.starts_at);
    judge_edit(discord, post.starts_at == NEW_TIME, &line)
}

async fn judge_seats(pool: &PgPool, discord: &Discord) -> Outcome {
    let slots = store::list_lfg_roles(pool, POST).await.unwrap()[0].slots;
    judge_edit(discord, slots == 3, &format!("**Tank** 0/{slots}"))
}

const TIMES: &[(&str, &[&str])] = &[("lfg_posts", &["created_at", "close_refresh_next_at"])];

static JOIN: Lane = Lane {
    name: "lfg_join",
    aged: TIMES,
    seed: |pool, discord| Box::pin(seed_shown(pool, discord, false)),
    act: |process| select(process, join()),
    recover,
    settle: None,
    judge: |pool, discord| Box::pin(judge(pool, discord, true)),
    twice: true,
};

static LEAVE: Lane = Lane {
    name: "lfg_leave",
    aged: TIMES,
    seed: |pool, discord| Box::pin(seed_shown(pool, discord, true)),
    act: |process| select(process, leave()),
    recover,
    settle: None,
    judge: |pool, discord| Box::pin(judge(pool, discord, false)),
    twice: true,
};

// Two more sweeps, for a staff edit with `/lfg-edit`.
static RESCHEDULE: Lane = Lane {
    name: "lfg_edit_time",
    aged: TIMES,
    seed: |pool, discord| Box::pin(seed_editable(pool, discord)),
    act: |process| select(process, reschedule()),
    recover,
    settle: None,
    judge: |pool, discord| Box::pin(judge_time(pool, discord)),
    twice: true,
};

static SEATS: Lane = Lane {
    name: "lfg_edit_seats",
    aged: TIMES,
    seed: |pool, discord| Box::pin(seed_editable(pool, discord)),
    act: |process| select(process, add_seats()),
    recover,
    settle: None,
    judge: |pool, discord| Box::pin(judge_seats(pool, discord)),
    twice: true,
};

#[tokio::test]
async fn a_killed_join_is_shown_after_the_restart() {
    let test = "a_killed_join_is_shown_after_the_restart";
    if let Some(sweep) = sweep(&JOIN, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
    }
}

#[tokio::test]
async fn a_killed_leave_is_shown_after_the_restart() {
    let test = "a_killed_leave_is_shown_after_the_restart";
    if let Some(sweep) = sweep(&LEAVE, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
    }
}

#[tokio::test]
async fn a_killed_time_edit_is_shown_after_the_restart() {
    let test = "a_killed_time_edit_is_shown_after_the_restart";
    if let Some(sweep) = sweep(&RESCHEDULE, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
    }
}

#[tokio::test]
async fn a_killed_seat_edit_is_shown_after_the_restart() {
    let test = "a_killed_seat_edit_is_shown_after_the_restart";
    if let Some(sweep) = sweep(&SEATS, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
    }
}

struct Fixture {
    db: TestDatabase,
    rest: MockRest,
    /// What Discord answers to an edit.
    status: Arc<AtomicU16>,
}

impl Fixture {
    async fn new(card: Option<&str>) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
        let db = TestDatabase::create(&url, &MIGRATIONS).await.unwrap();
        seed_post(db.pool(), card.map(Into::into), two_bot_core::now_iso()).await;
        let status = Arc::new(AtomicU16::new(200));
        let answer = Arc::clone(&status);
        let rest = MockRest::with_responder(move |request| {
            if request.method == "GET" {
                let found = json!([{"id": CARD, "channel_id": CHANNEL,
                    "author": {"id": BOT, "bot": true}, "nonce": lfg::lfg_nonce(POST)}]);
                return ScriptedResponse::json(200, found);
            }
            match answer.load(Ordering::SeqCst) {
                404 => ScriptedResponse::json(404, json!({"code": 10008, "message": "gone"})),
                code => ScriptedResponse::json(code, json!({"id": CARD})),
            }
        })
        .await;
        Self { db, rest, status }
    }

    fn answer_edits_with(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    /// Start the bot again and run its first sweep. Returns the edits it sent.
    async fn restart(&self, after: Duration) -> Vec<Value> {
        let before = self.edits().len();
        let pool = self.db.independent_pool().await.unwrap();
        let executor = governed(&pool, self.rest.origin());
        LfgInteractions::new(pool.clone())
            .sweep_lifecycle(
                &executor,
                GUILD,
                BOT.parse().unwrap(),
                OffsetDateTime::now_utc() + after,
                20,
            )
            .await
            .unwrap();
        pool.close().await;
        self.edits().split_off(before)
    }

    /// Every change sent to Discord, which may only be edits of the saved post.
    fn edits(&self) -> Vec<Value> {
        let requests = self.rest.requests();
        let changes = requests.iter().filter(|request| request.method != "GET");
        changes
            .map(|request: &RestRequest| {
                assert_eq!(request.method, "PATCH", "never a new post or a deletion");
                let card = format!("/api/v10/channels/{CHANNEL}/messages/{CARD}");
                assert_eq!(request.path, card);
                serde_json::from_slice(&request.body).unwrap()
            })
            .collect()
    }

    async fn pending(&self) -> bool {
        let state = store::get_lfg_close_refresh(self.db.pool(), GUILD, POST).await;
        state.unwrap().unwrap().pending
    }

    async fn finish(self) {
        self.rest.shutdown().await;
        self.db.close().await.unwrap();
    }
}

const NOW: Duration = Duration::ZERO;

fn assert_open_with_member(edits: &[Value]) {
    let [edit] = edits else {
        panic!("expected one edit, got {edits:?}");
    };
    assert!(edit["content"].as_str().unwrap().contains(MEMBER));
    assert_ne!(edit["components"], json!([]), "the menu must stay");
    assert_eq!(edit["allowed_mentions"], json!({"parse": []}));
}

fn assert_closed(edits: &[Value]) {
    let [edit] = edits else {
        panic!("expected one edit, got {edits:?}");
    };
    assert_eq!(edit["components"], json!([]), "a closed post has no menu");
}

#[tokio::test]
async fn repeated_restarts_edit_the_post_once() {
    let bot = Fixture::new(Some(CARD)).await;
    save_join(bot.db.pool()).await;
    assert_open_with_member(&bot.restart(NOW).await);
    for days in 0..3 {
        assert!(bot.restart(Duration::days(days)).await.is_empty());
    }
    bot.finish().await;
}

#[tokio::test]
async fn a_post_that_shows_its_list_is_left_alone() {
    let bot = Fixture::new(Some(CARD)).await;
    let executor = governed(bot.db.pool(), bot.rest.origin());
    let service = LfgInteractions::new(bot.db.pool().clone());
    let id = BOT.parse().unwrap();
    let joined = service.execute(&executor, join(), GUILD, MEMBER, CLICK, id);
    assert_eq!(joined.await.unwrap(), "LFG joined.");
    assert_open_with_member(&bot.edits());
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    // A member already on the list changes nothing.
    let again = store::signup_lfg(bot.db.pool(), GUILD, POST, "tank", MEMBER, JOINED).await;
    again.unwrap();
    assert!(!store::leave_lfg(bot.db.pool(), POST, STAFF).await.unwrap());
    assert!(!bot.pending().await);
    bot.finish().await;
}

/// Posts from before this version hold no note of an unfinished edit.
#[tokio::test]
async fn an_upgrade_does_not_edit_every_open_post() {
    let bot = Fixture::new(Some(CARD)).await;
    sqlx::query(
        "INSERT INTO lfg_signups (lfg_id, user_id, role_key, joined_at)
         VALUES ($1, $2, 'tank', now())",
    )
    .bind(POST)
    .bind(MEMBER)
    .execute(bot.db.pool())
    .await
    .unwrap();
    assert!(bot.restart(NOW).await.is_empty());
    bot.finish().await;
}

#[tokio::test]
async fn a_failed_edit_waits_across_restarts_and_then_succeeds_once() {
    for status in [403, 500] {
        let bot = Fixture::new(Some(CARD)).await;
        save_join(bot.db.pool()).await;
        bot.answer_edits_with(status);
        assert_eq!(bot.restart(NOW).await.len(), 1, "{status}");
        free_send_lane(bot.db.pool()).await;
        for minutes in [0, 1, 9] {
            let early = bot.restart(Duration::minutes(minutes)).await;
            assert!(early.is_empty(), "{status} after {minutes} min");
        }
        bot.answer_edits_with(200);
        assert_open_with_member(&bot.restart(Duration::minutes(11)).await);
        assert!(bot.restart(Duration::days(1)).await.is_empty());
        bot.finish().await;
    }
}

#[tokio::test]
async fn a_join_whose_own_edit_failed_is_shown_later() {
    let bot = Fixture::new(Some(CARD)).await;
    bot.answer_edits_with(500);
    let executor = governed(bot.db.pool(), bot.rest.origin());
    let service = LfgInteractions::new(bot.db.pool().clone());
    let id = BOT.parse().unwrap();
    let joined = service.execute(&executor, join(), GUILD, MEMBER, CLICK, id);
    assert!(joined.await.unwrap().contains("Message refresh failed"));
    bot.answer_edits_with(200);
    free_send_lane(bot.db.pool()).await;
    assert_open_with_member(&bot.restart(NOW).await);
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    bot.finish().await;
}

/// Issue 3774: the edit is saved, Discord refuses to show it, and the same
/// command again changes nothing. The next sweep must show the saved value.
#[tokio::test]
async fn a_staff_edit_whose_refresh_failed_is_shown_by_the_next_sweep() {
    let start = start_line(NEW_TIME);
    for (request, repeated, shown) in [
        (retitle(), retitle(), "Renamed raid"),
        (reschedule(), reschedule(), start.as_str()),
        (add_seats(), add_seats(), "**Tank** 0/3"),
    ] {
        let bot = Fixture::new(Some(CARD)).await;
        bot.answer_edits_with(500);
        let executor = governed(bot.db.pool(), bot.rest.origin());
        let service = LfgInteractions::new(bot.db.pool().clone());
        let id = BOT.parse().unwrap();
        let saved = service.execute(&executor, request, GUILD, STAFF, CLICK, id);
        let reply = saved.await.unwrap();
        assert!(reply.contains("could not be refreshed"), "{reply}");
        bot.answer_edits_with(200);
        free_send_lane(bot.db.pool()).await;
        let again = service.execute(&executor, repeated, GUILD, STAFF, CLICK + 1, id);
        let reply = again.await.unwrap();
        assert!(reply.contains("unchanged"), "{reply}");
        assert_eq!(bot.edits().len(), 1, "{shown}: only the refused edit");

        let edits = bot.restart(NOW).await;
        assert_eq!(edits.len(), 1, "{shown}: the sweep must edit the post");
        let content = edits[0]["content"].as_str().unwrap();
        assert!(content.contains(shown), "{content}");
        assert_ne!(edits[0]["components"], json!([]), "the menu must stay");
        assert!(bot.restart(Duration::days(1)).await.is_empty());
        bot.finish().await;
    }
}

#[tokio::test]
async fn a_staff_edit_that_was_shown_or_changed_nothing_is_left_alone() {
    let bot = Fixture::new(Some(CARD)).await;
    let executor = governed(bot.db.pool(), bot.rest.origin());
    let service = LfgInteractions::new(bot.db.pool().clone());
    let id = BOT.parse().unwrap();
    for (click, request) in [retitle, reschedule, add_seats].into_iter().enumerate() {
        for repeat in 0..2 {
            let click = CLICK + 2 * click as u64 + repeat;
            let edited = service.execute(&executor, request(), GUILD, STAFF, click, id);
            edited.await.unwrap();
            assert!(!bot.pending().await);
        }
    }
    assert_eq!(bot.edits().len(), 3, "one edit for each change");
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    bot.finish().await;
}

/// End the lease that an edit without a clear answer keeps on the send lane.
async fn free_send_lane(pool: &PgPool) {
    sqlx::query("UPDATE discord_send_admission SET in_flight_since_ms = 0, hold_until_ms = 0")
        .execute(pool)
        .await
        .unwrap();
}

/// A kill during a send keeps the lane for a minute, so the first sweep after
/// a quick restart is refused before it sends anything.
#[tokio::test]
async fn a_taken_send_lane_costs_no_backoff() {
    let bot = Fixture::new(Some(CARD)).await;
    save_join(bot.db.pool()).await;
    let lane = PgSendAdmission::new(bot.db.pool().clone(), TOKEN).unwrap();
    drop(lane.admit().await.unwrap());
    assert!(bot.restart(NOW).await.is_empty());
    free_send_lane(bot.db.pool()).await;
    assert_open_with_member(&bot.restart(Duration::minutes(1)).await);
    bot.finish().await;
}

#[tokio::test]
async fn a_deleted_post_is_not_replaced() {
    let bot = Fixture::new(Some(CARD)).await;
    save_join(bot.db.pool()).await;
    bot.answer_edits_with(404);
    assert_eq!(bot.restart(NOW).await.len(), 1);
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    bot.finish().await;
}

#[tokio::test]
async fn a_group_closed_before_the_restart_is_shown_closed_once() {
    for edit_failed_first in [false, true] {
        let bot = Fixture::new(Some(CARD)).await;
        save_join(bot.db.pool()).await;
        if edit_failed_first {
            bot.answer_edits_with(500);
            assert_eq!(bot.restart(NOW).await.len(), 1);
            bot.answer_edits_with(200);
            free_send_lane(bot.db.pool()).await;
        }
        let closed = store::close_lfg(bot.db.pool(), GUILD, POST, JOINED).await;
        assert!(closed.unwrap());
        assert_closed(&bot.restart(NOW).await);
        assert!(bot.restart(Duration::days(1)).await.is_empty());
        bot.finish().await;
    }
}

#[tokio::test]
async fn a_group_that_expired_while_the_bot_was_down_is_shown_closed_once() {
    let bot = Fixture::new(Some(CARD)).await;
    save_join(bot.db.pool()).await;
    sqlx::query("UPDATE lfg_posts SET starts_at = now() - interval '1 hour'")
        .execute(bot.db.pool())
        .await
        .unwrap();
    assert_closed(&bot.restart(NOW).await);
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    bot.finish().await;
}

/// A leave from a closed post, whose roster stays visible.
#[tokio::test]
async fn a_leave_from_a_closed_group_is_shown_without_reopening_it() {
    let bot = Fixture::new(Some(CARD)).await;
    save_join(bot.db.pool()).await;
    store::close_lfg(bot.db.pool(), GUILD, POST, JOINED)
        .await
        .unwrap();
    assert_closed(&bot.restart(NOW).await);
    assert!(store::leave_lfg(bot.db.pool(), POST, MEMBER).await.unwrap());
    let edits = bot.restart(NOW).await;
    assert_closed(&edits);
    assert!(!edits[0]["content"].as_str().unwrap().contains(MEMBER));
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    bot.finish().await;
}

/// The message id was never saved, so there is nothing to edit until the
/// existing search finds the post.
#[tokio::test]
async fn a_join_on_an_unrecorded_post_waits_for_its_message() {
    let bot = Fixture::new(None).await;
    save_join(bot.db.pool()).await;
    assert!(bot.restart(NOW).await.is_empty());
    assert!(bot.pending().await);
    assert_open_with_member(&bot.restart(Duration::minutes(6)).await);
    assert!(bot.restart(Duration::minutes(7)).await.is_empty());
    bot.finish().await;
}

/// Record a member event the way the gateway does.
async fn server_event(pool: &PgPool, guild: &str, event: &str, member: &str, at: &str) {
    let event = FunnelWrite {
        member_id: Some(member.into()),
        guild_id: guild.into(),
        event_type: event.into(),
        occurred_at: at.into(),
        source: "gateway".into(),
        metadata: None,
    };
    let (saved, _) = record_event(&CutoverDb::from_pool(pool.clone()), &event)
        .await
        .unwrap();
    assert!(saved);
}

const LEFT: &str = "2026-12-23T00:00:00.000Z";
const BACK: &str = "2026-12-24T00:00:00.000Z";

/// The leader takes the last seat of a full group and leaves the server.
#[tokio::test]
async fn a_member_who_left_the_server_frees_their_seat() {
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    save_join(pool).await;
    let seat = |member| store::signup_lfg(pool, GUILD, POST, "tank", member, JOINED);
    assert_eq!(seat(STAFF).await.unwrap(), SignupOutcome::Joined);
    bot.restart(NOW).await;
    server_event(pool, GUILD, "member_leave", STAFF, LEFT).await;
    assert_eq!(seat("newcomer").await.unwrap(), SignupOutcome::Full);

    let edits = bot.restart(NOW).await;
    assert_open_with_member(&edits);
    assert!(!edits[0]["content"].as_str().unwrap().contains(STAFF));
    let menu = &edits[0]["components"][0]["components"][0]["options"];
    assert_eq!(menu[0]["label"], "Tank (1/2)");
    assert!(bot.restart(Duration::days(1)).await.is_empty());
    assert_eq!(seat("newcomer").await.unwrap(), SignupOutcome::Joined);
    bot.finish().await;
}

#[tokio::test]
async fn everyone_else_keeps_their_seat() {
    const OTHER: &str = "1550102030405060999";
    for case in [
        "came back",
        "signed up after",
        "started",
        "closed",
        "other server",
    ] {
        let bot = Fixture::new(Some(CARD)).await;
        let pool = bot.db.pool();
        save_join(pool).await;
        let left = if case == "other server" { OTHER } else { GUILD };
        // The bot can miss a return. A later sign-up still proves it.
        let at = if case == "signed up after" {
            "2026-12-21T00:00:00.000Z"
        } else {
            LEFT
        };
        server_event(pool, left, "member_leave", MEMBER, at).await;
        match case {
            "came back" => server_event(pool, GUILD, "member_join", MEMBER, BACK).await,
            "started" => {
                sqlx::query("UPDATE lfg_posts SET starts_at = now() - interval '1 minute'")
                    .execute(pool)
                    .await
                    .unwrap();
            }
            "closed" => assert!(store::close_lfg(pool, GUILD, POST, BACK).await.unwrap()),
            _ => {}
        }
        bot.restart(NOW).await;
        let seats = store::list_lfg_signups(pool, POST).await.unwrap();
        assert_eq!(seats.len(), 1, "{case}");
        assert!(bot.restart(NOW).await.is_empty(), "{case}");
        bot.finish().await;
    }
}

/// A member whose return event was missed confirms their seat by selecting
/// their existing role again before the sweep runs.
#[tokio::test]
async fn returning_member_reselecting_same_role_keeps_their_seat() {
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    save_join(pool).await;
    bot.restart(NOW).await;
    let original = store::list_lfg_signups(pool, POST).await.unwrap()[0]
        .joined_at
        .clone();
    server_event(pool, GUILD, "member_leave", MEMBER, LEFT).await;

    // A stale replay at or before the leave must not defeat it.
    let stale = store::signup_lfg(pool, GUILD, POST, "tank", MEMBER, LEFT)
        .await
        .unwrap();
    assert_eq!(stale, SignupOutcome::Joined);
    assert_eq!(
        store::list_lfg_signups(pool, POST).await.unwrap()[0].joined_at,
        original
    );

    // Selecting the same role after the leave renews the seat.
    let executor = governed(pool, bot.rest.origin());
    let reply = LfgInteractions::new(pool.clone())
        .execute(
            &executor,
            join(),
            GUILD,
            MEMBER,
            CLICK,
            BOT.parse().unwrap(),
        )
        .await;
    assert_eq!(reply.unwrap(), "LFG joined.");
    let _ = bot.edits();

    let edits = bot.restart(NOW).await;
    let seats = store::list_lfg_signups(pool, POST).await.unwrap();
    assert_eq!(seats.len(), 1, "returning member must keep their seat");
    assert!(edits.is_empty(), "expected no removal edit, got {edits:?}");

    // A later leave still frees the renewed seat.
    let later = lfg::iso_millis_utc(OffsetDateTime::now_utc() + Duration::minutes(1));
    server_event(pool, GUILD, "member_leave", MEMBER, &later).await;
    bot.restart(NOW).await;
    assert!(store::list_lfg_signups(pool, POST)
        .await
        .unwrap()
        .is_empty());
    bot.finish().await;
}

/// While an earlier row's Discord edit waits, another group can start and
/// receive a leave event. The sweep must recheck start time at deletion time
/// instead of using the batch start time.
#[tokio::test]
async fn a_group_that_starts_mid_sweep_keeps_a_late_leavers_seat() {
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    save_join(pool).await;
    let mut earlier = store::get_lfg(pool, GUILD, POST).await.unwrap().unwrap();
    earlier.id = "earlier".into();
    earlier.created_at = JOINED.into();
    earlier.message_id = Some(CLICK.to_string());
    store::put_lfg(pool, &earlier, &[], false).await.unwrap();
    store::close_lfg(pool, GUILD, &earlier.id, BACK)
        .await
        .unwrap();
    let ok = ScriptedResponse::json(200, json!({"id": CARD}));
    let (rest, gate) = MockRest::start_gated(vec![ok.clone()], ok).await;
    let executor = governed(pool, rest.origin());
    let service = LfgInteractions::new(pool.clone());
    sqlx::query(
        "UPDATE lfg_posts SET starts_at = now() + make_interval(secs => 0.6) WHERE id = $1",
    )
    .bind(POST)
    .execute(pool)
    .await
    .unwrap();
    let (processed, ()) = tokio::join!(
        service.sweep_lifecycle(
            &executor,
            GUILD,
            BOT.parse().unwrap(),
            OffsetDateTime::now_utc(),
            20,
        ),
        async {
            gate.wait_for_request().await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            server_event(
                pool,
                GUILD,
                "member_leave",
                MEMBER,
                &two_bot_core::now_iso(),
            )
            .await;
            gate.release();
        }
    );
    assert_eq!(processed.unwrap(), 2);
    let seats = store::list_lfg_signups(pool, POST).await.unwrap();
    rest.shutdown().await;
    bot.finish().await;
    assert_eq!(seats.len(), 1);
}

/// A same-role click made before the member left must not renew the seat,
/// whether it waited on the runtime lock or arrived with an older snowflake.
#[tokio::test]
async fn a_pre_leave_click_does_not_renew_a_departed_seat() {
    // Case 1: click entered before the leave and waited on the runtime lock.
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    save_join(pool).await;
    bot.restart(NOW).await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg-runtime:{GUILD}:{POST}"))
        .execute(&mut *lock)
        .await
        .unwrap();
    let executor = governed(pool, bot.rest.origin());
    let service = LfgInteractions::new(pool.clone());
    let click = common::message_id_aged(std::time::Duration::ZERO, 1)
        .parse()
        .unwrap();
    let (reply, ()) = tokio::join!(
        biased;
        service.execute(&executor, join(), GUILD, MEMBER, click, BOT.parse().unwrap()),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            server_event(pool, GUILD, "member_leave", MEMBER, &two_bot_core::now_iso()).await;
            lock.commit().await.unwrap();
        }
    );
    reply.unwrap();
    bot.restart(NOW).await;
    bot.restart(Duration::minutes(10)).await;
    let seats = store::list_lfg_signups(pool, POST).await.unwrap();
    let at = two_bot_core::now_iso();
    let seat = |u| store::signup_lfg(pool, GUILD, POST, "tank", u, &at);
    seat(STAFF).await.unwrap();
    let result = seat("newcomer").await.unwrap();
    bot.finish().await;
    assert!(
        seats.iter().all(|s| s.joined_at == JOINED),
        "pre-leave click renewed a departed seat, newcomer got {result:?}"
    );
    assert_eq!(result, SignupOutcome::Joined);

    // Case 2: real snowflake created before the leave, arriving without lock wait.
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    save_join(pool).await;
    bot.restart(NOW).await;
    let left_at = lfg::iso_millis_utc(OffsetDateTime::now_utc() - Duration::seconds(10));
    server_event(pool, GUILD, "member_leave", MEMBER, &left_at).await;
    let executor = governed(pool, bot.rest.origin());
    let service = LfgInteractions::new(pool.clone());
    let delayed = common::message_id_aged(std::time::Duration::from_secs(20), 2)
        .parse()
        .unwrap();
    let reply = service
        .execute(
            &executor,
            join(),
            GUILD,
            MEMBER,
            delayed,
            BOT.parse().unwrap(),
        )
        .await;
    assert_eq!(reply.unwrap(), "LFG joined.");
    assert_eq!(
        store::list_lfg_signups(pool, POST).await.unwrap()[0].joined_at,
        JOINED
    );
    assert!(!bot.pending().await);
    bot.restart(NOW).await;
    assert!(store::list_lfg_signups(pool, POST)
        .await
        .unwrap()
        .is_empty());
    bot.finish().await;
}

/// Renewing joined_at reorders a crowded roster card. If the immediate edit
/// fails, the durable refresh flag must stay armed so the next sweep repairs it.
#[tokio::test]
async fn a_renewed_seat_whose_edit_fails_is_repaired_on_the_next_sweep() {
    let bot = Fixture::new(Some(CARD)).await;
    let pool = bot.db.pool();
    sqlx::query("UPDATE lfg_roles SET slots = 99")
        .execute(pool)
        .await
        .unwrap();
    save_join(pool).await;
    for i in 1..91 {
        store::signup_lfg(pool, GUILD, POST, "tank", &(CLICK + i).to_string(), LEFT)
            .await
            .unwrap();
    }
    let old = bot.restart(NOW).await;
    assert_open_with_member(&old);
    server_event(pool, GUILD, "member_leave", MEMBER, BACK).await;
    bot.answer_edits_with(403);
    let executor = governed(pool, bot.rest.origin());
    let reply = LfgInteractions::new(pool.clone())
        .execute(
            &executor,
            join(),
            GUILD,
            MEMBER,
            CLICK,
            BOT.parse().unwrap(),
        )
        .await
        .unwrap();
    assert!(reply.contains("refresh failed"));
    assert!(bot.pending().await);
    let target = bot.edits().pop().unwrap();
    free_send_lane(pool).await;
    bot.answer_edits_with(200);
    let retry = bot.restart(Duration::days(1)).await;
    let visible = |v: &Value| v["content"].as_str().unwrap().contains(MEMBER);
    assert_eq!(retry.len(), 1);
    assert_eq!(visible(&retry[0]), visible(&target));
    assert!(!bot.pending().await);
    bot.finish().await;
}

/// Recovering an unexpired orphan post must free departed seats before editing
/// the recovered message so the card shows the open slot immediately.
#[tokio::test]
async fn recovering_an_orphan_post_frees_departed_seats_before_refreshing() {
    let bot = Fixture::new(None).await;
    let pool = bot.db.pool();
    sqlx::query(
        "UPDATE lfg_posts
         SET created_at = now() - make_interval(mins => 6),
             starts_at = now() + make_interval(secs => 30)",
    )
    .execute(pool)
    .await
    .unwrap();
    let seat = |u, t| store::signup_lfg(pool, GUILD, POST, "tank", u, t);
    let joined_at = lfg::iso_millis_utc(OffsetDateTime::now_utc() - Duration::minutes(3));
    seat(MEMBER, &joined_at).await.unwrap();
    seat(STAFF, &joined_at).await.unwrap();
    server_event(
        pool,
        GUILD,
        "member_leave",
        MEMBER,
        &two_bot_core::now_iso(),
    )
    .await;
    let edits = bot.restart(NOW).await;
    assert_eq!(
        edits[0]["components"][0]["components"][0]["options"][0]["label"],
        "Tank (1/2)"
    );
    assert!(!edits[0]["content"].as_str().unwrap().contains(MEMBER));
    let next = seat("newcomer", &two_bot_core::now_iso()).await.unwrap();
    bot.restart(Duration::minutes(1)).await;
    let held = store::list_lfg_signups(pool, POST)
        .await
        .unwrap()
        .iter()
        .any(|s| s.user_id == MEMBER);
    bot.finish().await;
    assert_eq!(next, SignupOutcome::Joined);
    assert!(!held);
}
