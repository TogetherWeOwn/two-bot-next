#![cfg(feature = "db")]
//! Kill the bot at every save and every Discord change of a job, restart it
//! and count what a member sees. See `support/crash.rs`.

#[path = "support/crash.rs"]
mod crash;

use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::{AssertSqlSafe, PgPool};
use time::OffsetDateTime;
use twilight_model::application::interaction::Interaction;
use twilight_model::gateway::event::Event;
use two_bot_core::{
    giveaway_store::{self, GiveawayRow, NewDraw, NewGiveaway},
    leveling::LevelRoleReward,
    leveling_store,
    lfg::{self, LfgPost, LfgRole, LfgSelectAction, LfgStatus},
    lfg_store,
    send_admission::PgSendAdmission,
    stream_funnel::StreamOnline,
    stream_live_store::{deliver_go_live, LiveDeliveryConfig},
    MemStore, OnboardingGates, OnboardingMode,
};
use two_bot_discord::{
    giveaway::GiveawayRuntime,
    lfg_interactions::{LfgInteractions, LfgRequest},
    pipeline::MessageEligibility,
    ActionExecutor, LevelingRuntime, OrderedLevelingPipeline,
};

use crash::{history_hidden, sweep, Discord, Lane, Outcome, Process, Work, BOT, TOKEN};

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const STAFF: &str = "1550102030405060811";
const MEMBER: &str = "1550102030405060821";

static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../cutover/migrations");

/// The executor production builds, send lane included.
fn executor(process: &Process) -> ActionExecutor {
    let lane = PgSendAdmission::new(process.pool.clone(), TOKEN).unwrap();
    ActionExecutor::with_admission(
        TOKEN.to_owned(),
        Some(process.discord.clone()),
        Arc::new(lane),
    )
    .unwrap()
}

fn slash(id: u64, name: &str, options: Value) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": id.to_string(), "token": "fixture", "type": 2, "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": "8", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": STAFF, "username": "staff", "discriminator": "0"}},
        "data": {"id": "4444", "name": name, "type": 1, "options": options}
    }))
    .unwrap()
}

const GIVEAWAY_TIMES: &[(&str, &[&str])] = &[
    (
        "giveaways",
        &["ends_at", "claimed_at", "created_at", "updated_at"],
    ),
    ("giveaway_draws", &["drawn_at"]),
    ("automation_audit_log", &["created_at"]),
];
const GIVEAWAY: &str = "1550102030405060900";

/// Two supervised jobs run every 15 seconds and retry errors, one that draws and
/// one that edits countdowns and looks for lost messages. Either can come first,
/// and here the draw does. See [`giveaway_search_first`] for the other order.
fn giveaway_recover(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let runtime = GiveawayRuntime::new(process.pool.clone(), executor(&process));
        let _ = runtime.tick(GUILD).await;
        let _ = runtime.refresh(GUILD).await;
    })
}

fn giveaway_search_first(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let runtime = GiveawayRuntime::new(process.pool.clone(), executor(&process));
        let _ = runtime.refresh(GUILD).await;
        let _ = runtime.tick(GUILD).await;
    })
}

/// Staff cancel or end the giveaway a minute after its create, when a killed
/// process keeps the send lane from nobody any more. The bot may not look for the
/// message yet, so only the restart after that one can turn its button off. An
/// earlier command is not covered. Its own edit of a message that the bot knows
/// can find the lane taken, and nothing repeats that edit.
fn giveaway_staff(process: Process, command: &'static str) -> Work<'static, ()> {
    Box::pin(async move {
        let saved = giveaway_store::get_giveaway(&process.pool, GUILD, GIVEAWAY).await;
        let now = OffsetDateTime::now_utc();
        let ready = |row: GiveawayRow| now - row.created_at > time::Duration::minutes(1);
        if saved.unwrap().is_some_and(ready) {
            let options = json!([{"name": command, "type": 1, "options": [
                {"name": "id", "type": 3, "value": GIVEAWAY},
            ]}]);
            GiveawayRuntime::new(process.pool.clone(), executor(&process))
                .command(&slash(1550102030405060902, "giveaway", options))
                .await;
        }
        giveaway_recover(process).await;
    })
}

fn create_giveaway<const MINUTES: i64>(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let create = slash(
            GIVEAWAY.parse().unwrap(),
            "giveaway",
            json!([{"name": "create", "type": 1, "options": [
                {"name": "prize", "type": 3, "value": "Test prize"},
                {"name": "duration-minutes", "type": 4, "value": MINUTES},
                {"name": "winners", "type": 4, "value": 1},
                {"name": "channel", "type": 7, "value": CHANNEL},
            ]}]),
        );
        GiveawayRuntime::new(process.pool.clone(), executor(&process))
            .command(&create)
            .await;
    })
}

async fn seed_giveaway(pool: &PgPool, discord: &Discord, ends_in: time::Duration) {
    let now = OffsetDateTime::now_utc();
    let input = NewGiveaway {
        guild_id: GUILD.into(),
        id: GIVEAWAY.into(),
        prize: "Test prize".into(),
        channel_id: CHANNEL.into(),
        message_id: "pending".into(),
        created_by: STAFF.into(),
        winners_count: 1,
        ends_at: now + ends_in,
        requirements_json: json!({}),
        max_entries: 1_000,
        draw_nonce: two_bot_core::giveaway::mint_draw_nonce(),
        created_at: now,
    };
    giveaway_store::create_admitted(pool, &input).await.unwrap();
    let card = discord.post(CHANNEL, "Giveaway: Test prize").to_string();
    giveaway_store::attach_message(pool, GUILD, GIVEAWAY, &card)
        .await
        .unwrap();
}

/// Settle a held giveaway as staff do, with the SQL in the runbook. Returns
/// whether the runbook listed one.
fn settle_held_giveaway<'a>(pool: &'a PgPool, discord: &'a Discord) -> Work<'a, bool> {
    Box::pin(async move {
        let runbook = include_str!("../../../docs/runbook.md");
        let heading = "### Winners posts that are retried or held";
        let (_, section) = runbook.split_once(heading).unwrap();
        let sql = |number: usize| {
            let block = section.split("```sql\n").nth(number).unwrap();
            let sql = block.split("```").next().unwrap().trim();
            sql.trim_end_matches(';').replace("<guild>", GUILD)
        };
        let list = format!("SELECT to_jsonb(held) FROM ({}) held", sql(1));
        let listed: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(list))
            .fetch_all(pool)
            .await
            .unwrap();
        let [row] = listed.as_slice() else {
            return false;
        };
        let posts = discord.visible(CHANNEL);
        let there = posts.iter().filter(|post| post.content.contains("<@"));
        let release = sql(2)
            .replace("<id>", GIVEAWAY)
            .replace("<updated_at>", row["updated_at"].as_str().unwrap())
            .replace("<draw_no>", &row["draw_no"].to_string())
            .replace("<posts there>", &there.count().to_string());
        let released = sqlx::raw_sql(AssertSqlSafe(release)).execute(pool).await;
        assert_eq!(released.unwrap().rows_affected(), 1);
        true
    })
}

/// How often each of `members` is named as a winner. Winners that are all
/// there without a saved receipt are not settled.
async fn judge_winners(pool: &PgPool, discord: &Discord, members: u64) -> Outcome {
    let saved = giveaway_store::get_giveaway(pool, GUILD, GIVEAWAY).await;
    let posts = discord.visible(CHANNEL);
    let first: u64 = MEMBER.parse().unwrap();
    let mentions = |winner: u64| {
        let mention = format!("<@{}>", first + winner);
        let named = posts.iter().filter(|post| post.content.contains(&mention));
        named.count()
    };
    let counts: Vec<usize> = (0..members).map(mentions).collect();
    let furthest = counts.iter().max_by_key(|count| count.abs_diff(1));
    match Outcome::of(*furthest.unwrap(), 1, false) {
        Outcome::Once if saved.unwrap().unwrap().announced_at.is_none() => Outcome::Stray,
        outcome => outcome,
    }
}

/// The giveaway stays open here. See [`GIVEAWAY_ONE_MINUTE`] and the lanes
/// after it for one that ends before the bot may look for its message.
static GIVEAWAY_CREATE: Lane = Lane {
    name: "giveaway_create",
    aged: GIVEAWAY_TIMES,
    seed: |_, _| Box::pin(async {}),
    act: create_giveaway::<1440>,
    recover: giveaway_recover,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let saved = giveaway_store::get_giveaway(pool, GUILD, GIVEAWAY)
                .await
                .unwrap();
            let cards = discord.visible(CHANNEL);
            let Some(saved) = saved else {
                assert!(cards.is_empty());
                return Outcome::Unsaved;
            };
            match cards.as_slice() {
                [] => Outcome::Held,
                [card] if card.id.to_string() == saved.message_id => Outcome::Once,
                // The button of a card the bot does not know refuses everyone.
                [_] => Outcome::Stray,
                _ => Outcome::Repeated,
            }
        })
    },
    twice: false,
};

#[tokio::test]
async fn giveaway_create() {
    if let Some(sweep) = sweep(&GIVEAWAY_CREATE, "giveaway_create", &MIGRATIONS).await {
        // #3499: a card that was never sent waits for staff.
        let mut allowed = vec![Outcome::Once, Outcome::Unsaved, Outcome::Held];
        if history_hidden() {
            allowed.push(Outcome::Stray);
        }
        sweep.assert_only(&allowed);
        assert!(!sweep.blocks_lane);
    }
}

/// An ended giveaway whose message is there. Its button must be off, and there
/// must be `winners` winners posts. A message that the bot had to look for is
/// edited once.
async fn judge_ended(pool: &PgPool, discord: &Discord, winners: usize) -> Outcome {
    let saved = giveaway_store::get_giveaway(pool, GUILD, GIVEAWAY).await;
    let (cards, posts): (Vec<_>, Vec<_>) = discord
        .visible(CHANNEL)
        .into_iter()
        .partition(|message| message.components.is_array());
    let Some(saved) = saved.unwrap() else {
        assert!(cards.is_empty() && posts.is_empty());
        return Outcome::Unsaved;
    };
    let off = |card: &crash::Message| card.components[0]["components"][0]["disabled"] == true;
    let entries = giveaway_store::entry_count(pool, GUILD, GIVEAWAY).await;
    assert_eq!(entries.unwrap(), 0);
    match cards.as_slice() {
        _ if posts.len() > winners || cards.len() > 1 => Outcome::Repeated,
        [card] if !off(card) => Outcome::Stray,
        [card] if saved.message_id == "pending" && card.edits != 1 => Outcome::Repeated,
        [_] if posts.len() == winners => Outcome::Once,
        _ => Outcome::Held,
    }
}

/// A giveaway that ends before or while the bot looks for its lost message.
const fn ended(
    name: &'static str,
    act: fn(Process) -> Work<'static, ()>,
    recover: fn(Process) -> Work<'static, ()>,
) -> Lane {
    Lane {
        name,
        aged: GIVEAWAY_TIMES,
        seed: |_, _| Box::pin(async {}),
        act,
        recover,
        settle: None,
        judge: |pool, discord| Box::pin(judge_ended(pool, discord, 1)),
        twice: false,
    }
}

static GIVEAWAY_ONE_MINUTE: Lane = ended(
    "giveaway_one_minute",
    create_giveaway::<1>,
    giveaway_recover,
);
static GIVEAWAY_ONE_MINUTE_SEARCH_FIRST: Lane = ended(
    "giveaway_one_minute_search_first",
    create_giveaway::<1>,
    giveaway_search_first,
);
/// Down for ten minutes, past the deadline.
static GIVEAWAY_FOUR_MINUTES: Lane = ended(
    "giveaway_four_minutes",
    create_giveaway::<4>,
    giveaway_recover,
);
static GIVEAWAY_FOUR_MINUTES_SEARCH_FIRST: Lane = ended(
    "giveaway_four_minutes_search_first",
    create_giveaway::<4>,
    giveaway_search_first,
);
static GIVEAWAY_STAFF_END: Lane = ended("giveaway_staff_end", create_giveaway::<1440>, |process| {
    giveaway_staff(process, "end")
});
static GIVEAWAY_STAFF_CANCEL: Lane = Lane {
    judge: |pool, discord| Box::pin(judge_ended(pool, discord, 0)),
    ..ended(
        "giveaway_staff_cancel",
        create_giveaway::<1440>,
        |process| giveaway_staff(process, "cancel"),
    )
};

async fn closes_the_message(lane: &'static Lane, test: &'static str) {
    if let Some(sweep) = sweep(lane, test, &MIGRATIONS).await {
        // #3499: a message that was never sent waits for staff.
        let mut allowed = vec![Outcome::Once, Outcome::Unsaved, Outcome::Held];
        if history_hidden() {
            allowed.push(Outcome::Stray);
        }
        sweep.assert_only(&allowed);
        assert!(!sweep.blocks_lane);
    }
}

#[tokio::test]
async fn giveaway_one_minute() {
    closes_the_message(&GIVEAWAY_ONE_MINUTE, "giveaway_one_minute").await;
}

#[tokio::test]
async fn giveaway_one_minute_search_first() {
    let test = "giveaway_one_minute_search_first";
    closes_the_message(&GIVEAWAY_ONE_MINUTE_SEARCH_FIRST, test).await;
}

#[tokio::test]
async fn giveaway_four_minutes() {
    closes_the_message(&GIVEAWAY_FOUR_MINUTES, "giveaway_four_minutes").await;
}

#[tokio::test]
async fn giveaway_four_minutes_search_first() {
    let test = "giveaway_four_minutes_search_first";
    closes_the_message(&GIVEAWAY_FOUR_MINUTES_SEARCH_FIRST, test).await;
}

#[tokio::test]
async fn giveaway_staff_end() {
    closes_the_message(&GIVEAWAY_STAFF_END, "giveaway_staff_end").await;
}

#[tokio::test]
async fn giveaway_staff_cancel() {
    closes_the_message(&GIVEAWAY_STAFF_CANCEL, "giveaway_staff_cancel").await;
}

static GIVEAWAY_DRAW: Lane = Lane {
    name: "giveaway_draw",
    aged: GIVEAWAY_TIMES,
    seed: |pool, discord| {
        Box::pin(async move {
            seed_giveaway(pool, discord, time::Duration::seconds(-1)).await;
            sqlx::query(
                "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, entered_at)
                 VALUES ($1, $2, $3, now())",
            )
            .bind(GUILD)
            .bind(GIVEAWAY)
            .bind(MEMBER)
            .execute(pool)
            .await
            .unwrap();
        })
    },
    act: giveaway_recover,
    recover: giveaway_recover,
    settle: Some(settle_held_giveaway),
    judge: |pool, discord| {
        Box::pin(async move {
            let draws = giveaway_store::get_draws(pool, GUILD, GIVEAWAY)
                .await
                .unwrap();
            assert_eq!(draws.len(), 1, "a restart must never draw again");
            judge_winners(pool, discord, 1).await
        })
    },
    twice: false,
};

#[tokio::test]
async fn giveaway_draw() {
    if let Some(sweep) = sweep(&GIVEAWAY_DRAW, "giveaway_draw", &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}

const WINNERS: u64 = 100;

/// A drawn round with more winners than one message holds.
static GIVEAWAY_MANY_WINNERS: Lane = Lane {
    name: "giveaway_many_winners",
    aged: GIVEAWAY_TIMES,
    seed: |pool, discord| {
        Box::pin(async move {
            seed_giveaway(pool, discord, time::Duration::seconds(-1)).await;
            let now = OffsetDateTime::now_utc();
            let claimed = giveaway_store::claim_due_giveaway(pool, GUILD, now, now, "claim").await;
            let status = claimed.unwrap().unwrap().status;
            let first: u64 = MEMBER.parse().unwrap();
            let winners: Vec<String> = (0..WINNERS).map(|n| (first + n).to_string()).collect();
            let draw = NewDraw {
                guild_id: GUILD.into(),
                giveaway_id: GIVEAWAY.into(),
                draw_no: 0,
                drawn_at: now,
                eligible_count: WINNERS as i32,
                eligible_hash: "0".repeat(64),
                seed: "1".repeat(64),
                winner_ids: json!(winners),
                reroll_kind: None,
            };
            giveaway_store::commit_draw_from(pool, &draw, "claim", now, &status)
                .await
                .unwrap()
                .unwrap();
        })
    },
    act: giveaway_recover,
    recover: giveaway_recover,
    settle: Some(settle_held_giveaway),
    judge: |pool, discord| Box::pin(judge_winners(pool, discord, WINNERS)),
    twice: false,
};

#[tokio::test]
async fn giveaway_many_winners() {
    if let Some(sweep) = sweep(&GIVEAWAY_MANY_WINNERS, "giveaway_many_winners", &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}

const LFG_TIMES: &[(&str, &[&str])] = &[
    (
        "lfg_posts",
        &["created_at", "closed_at", "close_refresh_next_at"],
    ),
    ("automation_audit_log", &["created_at"]),
];
const LFG_ROLES: &str = "tank:Tank:2";
const LFG_CREATE: u64 = 1550102030405060901;
const LFG_POST: &str = "lfg-1550102030405060901";

fn lfg_roles() -> Vec<LfgRole> {
    lfg::spec_roles(LFG_POST, &lfg::parse_role_spec(LFG_ROLES).unwrap())
}

async fn lfg_request(process: &Process, request: LfgRequest, actor: &str, interaction: u64) {
    let _ = LfgInteractions::new(process.pool.clone())
        .execute(
            &executor(process),
            request,
            GUILD,
            actor,
            interaction,
            BOT.parse().unwrap(),
        )
        .await;
}

fn lfg_recover(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let _ = LfgInteractions::new(process.pool.clone())
            .sweep_lifecycle(
                &executor(&process),
                GUILD,
                BOT.parse().unwrap(),
                OffsetDateTime::now_utc(),
                20,
            )
            .await;
    })
}

fn lfg_create(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let request = LfgRequest::Create {
            title: "Test raid".into(),
            starts_at: "2199-01-01T00:00:00.000Z".into(),
            roles: LFG_ROLES.into(),
            channel_id: CHANNEL.into(),
        };
        lfg_request(&process, request, STAFF, LFG_CREATE).await;
    })
}

fn seed_lfg<'a>(pool: &'a PgPool, discord: &'a Discord) -> Work<'a, ()> {
    Box::pin(async move {
        let post = LfgPost {
            id: LFG_POST.into(),
            guild_id: GUILD.into(),
            channel_id: CHANNEL.into(),
            message_id: Some(discord.post(CHANNEL, "LFG: Test raid").to_string()),
            title: "Test raid".into(),
            starts_at: "2199-01-01T00:00:00.000Z".into(),
            status: LfgStatus::Open,
            created_by: STAFF.into(),
            created_at: two_bot_core::now_iso(),
            closed_at: None,
        };
        lfg_store::put_lfg(pool, &post, &lfg_roles(), true)
            .await
            .unwrap();
    })
}

static LFG_CREATE_LANE: Lane = Lane {
    name: "lfg_create",
    aged: LFG_TIMES,
    seed: |_, _| Box::pin(async {}),
    act: lfg_create,
    recover: lfg_recover,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let saved = lfg_store::get_lfg(pool, GUILD, LFG_POST).await.unwrap();
            let cards = discord.visible(CHANNEL);
            let Some(saved) = saved else {
                assert!(cards.is_empty());
                return Outcome::Unsaved;
            };
            let known = |card: &crash::Message| {
                saved.message_id.as_deref() == Some(card.id.to_string().as_str())
            };
            match cards.as_slice() {
                [] => {
                    let recorded: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                            SELECT 1 FROM announcements_audit_log
                             WHERE guild_id = $1 AND target_key = $2
                               AND action = 'lfg.close_unposted'
                               AND outcome = 'unposted'
                        )",
                    )
                    .bind(GUILD)
                    .bind(LFG_POST)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    let still_searching: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                            SELECT 1 FROM lfg_posts
                             WHERE guild_id = $1 AND id = $2
                               AND status = 'open' AND message_id IS NULL
                               AND close_refresh_attempts > 0
                        )",
                    )
                    .bind(GUILD)
                    .bind(LFG_POST)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    let held = match saved.status {
                        LfgStatus::Closed => recorded,
                        LfgStatus::Open => still_searching,
                    };
                    Outcome::of(0, 1, held)
                }
                [card] if known(card) && saved.status == LfgStatus::Open => Outcome::Once,
                [_] => Outcome::Stray,
                _ => Outcome::Repeated,
            }
        })
    },
    twice: false,
};

#[tokio::test]
async fn lfg_create_survives() {
    if let Some(sweep) = sweep(&LFG_CREATE_LANE, "lfg_create_survives", &MIGRATIONS).await {
        // #3499: a post that was never sent is closed with an explicit audit row,
        // warning, and metric instead of silently disappearing.
        let mut allowed = vec![Outcome::Once, Outcome::Unsaved, Outcome::Held];
        if history_hidden() {
            allowed.push(Outcome::Stray);
        }
        sweep.assert_only(&allowed);
        assert!(!sweep.blocks_lane);
        assert_eq!(sweep.after_another_kill(), Outcome::Unsaved);
    }
}

static LFG_JOIN: Lane = Lane {
    name: "lfg_join",
    aged: LFG_TIMES,
    seed: seed_lfg,
    act: |process| {
        Box::pin(async move {
            let join = LfgRequest::Select(LfgSelectAction::Signup {
                post_id: LFG_POST.into(),
                role_key: lfg_roles()[0].role_key.clone(),
            });
            lfg_request(&process, join, MEMBER, LFG_CREATE + 1).await;
        })
    },
    recover: lfg_recover,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let joined = lfg_store::list_lfg_signups(pool, LFG_POST).await.unwrap();
            let shown = discord.visible(CHANNEL)[0].content.contains(MEMBER);
            match (joined.len(), shown) {
                (0, false) => Outcome::Unsaved,
                (1, true) => Outcome::Once,
                // Saved, but the card still shows the old list.
                (1, false) => Outcome::Stray,
                _ => Outcome::Repeated,
            }
        })
    },
    twice: false,
};

#[tokio::test]
async fn lfg_join() {
    if let Some(sweep) = sweep(&LFG_JOIN, "lfg_join", &MIGRATIONS).await {
        // #3499 / #3697: signup arms close_refresh_pending in the same transaction,
        // so restart sweep refreshes the Discord card once.
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
        assert!(!sweep.blocks_lane);
    }
}

static LFG_CLOSE: Lane = Lane {
    name: "lfg_close",
    aged: LFG_TIMES,
    seed: seed_lfg,
    act: |process| {
        Box::pin(async move {
            let close = LfgRequest::Close {
                post_id: LFG_POST.into(),
            };
            lfg_request(&process, close, STAFF, LFG_CREATE + 1).await;
        })
    },
    recover: lfg_recover,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let saved = lfg_store::get_lfg(pool, GUILD, LFG_POST).await.unwrap();
            let edited = discord.visible(CHANNEL)[0].edits > 0;
            match (saved.unwrap().status, edited) {
                (LfgStatus::Open, _) => Outcome::Unsaved,
                (LfgStatus::Closed, true) => Outcome::Once,
                (LfgStatus::Closed, false) => Outcome::Stray,
            }
        })
    },
    twice: true,
};

#[tokio::test]
async fn lfg_close() {
    if let Some(sweep) = sweep(&LFG_CLOSE, "lfg_close", &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Unsaved]);
        assert!(!sweep.blocks_lane);
    }
}

/// The time of a post is over, and the bot never saved the id of its message.
static LFG_END: Lane = Lane {
    name: "lfg_end",
    aged: LFG_TIMES,
    seed: |pool, discord| {
        Box::pin(async move {
            let minutes_ago = |minutes: i64| {
                let at = OffsetDateTime::now_utc() - time::Duration::minutes(minutes);
                lfg::iso_millis_utc(at)
            };
            let post = LfgPost {
                id: LFG_POST.into(),
                guild_id: GUILD.into(),
                channel_id: CHANNEL.into(),
                message_id: None,
                title: "Test raid".into(),
                starts_at: minutes_ago(16),
                status: LfgStatus::Open,
                created_by: STAFF.into(),
                created_at: minutes_ago(17),
                closed_at: None,
            };
            lfg_store::put_lfg(pool, &post, &lfg_roles(), true)
                .await
                .unwrap();
            let menu = json!({"type": 3, "custom_id": lfg::lfg_custom_id(LFG_POST)});
            let row = json!({"type": 1, "components": [menu]});
            discord.post_body(CHANNEL, &json!({"content": "LFG", "components": [row]}));
        })
    },
    act: lfg_recover,
    recover: lfg_recover,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let saved = lfg_store::get_lfg(pool, GUILD, LFG_POST).await.unwrap();
            match (saved.unwrap().status, discord.visible(CHANNEL).as_slice()) {
                (LfgStatus::Open, [_]) => Outcome::Unsaved,
                (LfgStatus::Closed, [card]) if card.components == json!([]) => Outcome::Once,
                (LfgStatus::Closed, [_]) => Outcome::Stray,
                _ => Outcome::Repeated,
            }
        })
    },
    twice: true,
};

#[tokio::test]
async fn lfg_end() {
    if let Some(sweep) = sweep(&LFG_END, "lfg_end", &MIGRATIONS).await {
        let mut allowed = vec![Outcome::Once];
        if history_hidden() {
            // Nobody can say where the message is.
            allowed.push(Outcome::Stray);
        }
        sweep.assert_only(&allowed);
        assert!(!sweep.blocks_lane);
    }
}

const LEVEL_ROLE: &str = "1550102030405060831";

/// The gateway replays the message after a restart, because the kill came
/// before its checkpoint.
fn level_message(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let sent_at = "2026-12-22T00:00:00.000Z";
        let message = json!({
            "id": "1550102030405060902", "guild_id": GUILD, "channel_id": CHANNEL,
            "author": {"id": MEMBER, "username": "member", "discriminator": "0", "bot": false},
            "content": "hello there", "timestamp": sent_at.replace('Z', "+00:00"),
            "edited_timestamp": null, "tts": false, "mention_everyone": false, "mentions": [],
            "mention_roles": [], "attachments": [], "embeds": [], "pinned": false, "type": 0,
            "components": []
        });
        let event = Event::MessageCreate(Box::new(serde_json::from_value(message).unwrap()));
        let runtime = LevelingRuntime::new(
            process.pool.clone(),
            Arc::new(executor(&process)),
            GUILD.parse().unwrap(),
            OnboardingGates {
                mode: OnboardingMode::Legacy,
                dry_run: false,
            },
        );
        let _ = OrderedLevelingPipeline::new(MemStore::new(), Some(runtime))
            .handle_at(&event, sent_at, MessageEligibility::default())
            .await;
    })
}

static LEVEL_ROLE_LANE: Lane = Lane {
    name: "level_role",
    aged: &[],
    seed: |pool, _| {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO member_levels (guild_id, member_id, xp, imported_xp, updated_at)
                 VALUES ($1, $2, 90, 90, now())",
            )
            .bind(GUILD)
            .bind(MEMBER)
            .execute(pool)
            .await
            .unwrap();
            let reward = LevelRoleReward {
                level: 1,
                role_id: LEVEL_ROLE.into(),
            };
            leveling_store::replace_role_rewards(pool, GUILD, &[reward])
                .await
                .unwrap();
        })
    },
    act: level_message,
    recover: level_message,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let profile = leveling_store::profile(pool, GUILD, MEMBER).await.unwrap();
            assert_eq!(profile.xp, 105, "a replay must add the message once");
            Outcome::of(discord.roles(MEMBER).len(), 1, false)
        })
    },
    twice: false,
};

#[tokio::test]
async fn level_role() {
    if let Some(sweep) = sweep(&LEVEL_ROLE_LANE, "level_role", &MIGRATIONS).await {
        // #3498: a replay skips the role.
        sweep.assert_only(&[Outcome::Once, Outcome::Lost]);
    }
}

/// Twitch sends the notification again until it gets an answer.
fn go_live(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let config = LiveDeliveryConfig {
            broadcasters: vec!["1234".into()],
            channel_id: CHANNEL.into(),
            invite_url: "https://discord.gg/fixture".into(),
        };
        let stream = StreamOnline {
            broadcaster_user_id: "1234".into(),
            broadcaster_login: "fixture".into(),
            started_at: two_bot_core::temporal::Moment::parse("2026-12-22T00:00:00Z")
                .expect("stream start"),
        };
        deliver_go_live(&process.pool, &executor(&process), &config, &stream).await;
    })
}

static GO_LIVE: Lane = Lane {
    name: "go_live",
    aged: &[("stream_live_claims", &["claimed_at", "send_started_at"])],
    seed: |_, _| Box::pin(async {}),
    act: go_live,
    recover: go_live,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let fenced: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM stream_live_claims
                     WHERE send_started_at IS NOT NULL AND delivered_at IS NULL
                )",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            Outcome::of(discord.visible(CHANNEL).len(), 1, fenced)
        })
    },
    twice: false,
};

#[tokio::test]
async fn go_live_survives() {
    if let Some(sweep) = sweep(&GO_LIVE, "go_live_survives", &MIGRATIONS).await {
        // #3499: a post that may have been sent stays fenced and is never sent again;
        // suppressing the retry emits an explicit warning and increments the metric.
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}
