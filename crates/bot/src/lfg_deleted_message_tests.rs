//! Somebody deletes the message of an LFG post. The events are gateway frames, and the
//! bot and its database are the real ones. Discord is never called.

use super::{gates, message, wait_for_timeout, CommandRuntime, GUILD};
use crate::command_runtime::{DISPATCH_LIMITS, LANE_LFG_DELETES, LANE_MESSAGES};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use twilight_gateway::{Event, EventTypeFlags};
use twilight_model::gateway::payload::incoming::MessageCreate;
use two_bot_core::automation_quota::QuotaWriteError;
use two_bot_core::lfg::{LfgPost, LfgRole, LfgStatus, SignupOutcome};
use two_bot_core::router::{InteractionRouter, RouterGates};
use two_bot_core::{
    backup::guild_config::{LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID},
    lfg_store,
};
use two_bot_discord::ActionExecutor;
use two_bot_testsupport::TestDatabase;

const CHANNEL: &str = "3333";
const NOW: &str = "2026-12-20T00:00:00.000Z";

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("isolated migrated disposable DB")
}

fn bot(pool: &PgPool, guild: u64, router: InteractionRouter) -> Arc<CommandRuntime> {
    // Nothing listens on this port, so a call to Discord would fail.
    let discord = Some("http://127.0.0.1:9".to_owned());
    let executor = ActionExecutor::with_proxy("lfg-deleted-message".to_owned(), discord).unwrap();
    CommandRuntime::new(pool.clone(), executor, router, guild, false)
}

/// Saves the open post `lfg-<n>`, whose message is `5000 + n`.
async fn save(pool: &PgPool, guild: u64, n: u64) -> Result<(), QuotaWriteError> {
    let post = LfgPost {
        id: format!("lfg-{n}"),
        guild_id: guild.to_string(),
        channel_id: CHANNEL.to_owned(),
        message_id: Some((5000 + n).to_string()),
        title: format!("Raid {n}"),
        starts_at: "2099-01-01T00:00:00.000Z".to_owned(),
        status: LfgStatus::Open,
        created_by: "77".to_owned(),
        created_at: NOW.to_owned(),
        closed_at: None,
    };
    let role = LfgRole {
        lfg_id: post.id.clone(),
        role_key: "tank".to_owned(),
        label: "Tank".to_owned(),
        slots: 2,
        position: 0,
    };
    lfg_store::put_lfg(pool, &post, &[role], true).await
}

fn parse_event(kind: &str, data: Value) -> Event {
    let frame = json!({"op": 0, "s": 1, "t": kind, "d": data}).to_string();
    let event = twilight_gateway::parse(frame, EventTypeFlags::all());
    Event::from(event.unwrap().unwrap())
}

fn member_message(id: u64, guild: u64) -> Event {
    let mut msg = message(id, CHANNEL.parse().expect("channel"), false, Some(guild));
    msg.content = "hello".to_owned();
    msg.member = Some(
        serde_json::from_value(json!({
            "roles": [], "joined_at": null, "deaf": false, "mute": false, "flags": 0
        }))
        .expect("complete member facts"),
    );
    Event::MessageCreate(Box::new(MessageCreate {
        channel_type: None,
        message: msg,
    }))
}

fn admit(bot: &Arc<CommandRuntime>, event: &Event) -> bool {
    bot.dispatch_received(event, true, tokio::time::Instant::now(), NOW)
}

/// Hands the bot a frame as the gateway does and waits until it is handled.
async fn receive(bot: &Arc<CommandRuntime>, kind: &str, data: Value) {
    bot.dispatch_remaining(&parse_event(kind, data));
    let idle = || (0..DISPATCH_LIMITS.len()).all(|lane| bot.lane_in_flight(lane) == 0);
    wait_for_timeout(idle, "the event", Duration::from_secs(20)).await;
}

async fn open_posts(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM lfg_posts WHERE status = 'open' ORDER BY message_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn deleting_the_message_closes_the_post() {
    let live = LIVE_GUILD_ID.parse().unwrap();
    let mut pilot = InteractionRouter::new(RouterGates {
        configured_guild: Some(live),
        ..gates(false, false)
    });
    pilot.enable_lfg_pilot(
        LIVE_BOT_APPLICATION_ID.parse().unwrap(),
        "326474832151838731",
    );
    let full = InteractionRouter::new(gates(false, true));

    for (guild, router) in [(GUILD, full), (live, pilot)] {
        let db = database().await;
        let pool = db.pool();
        let bot = bot(pool, guild, router);
        for n in 0..20 {
            save(pool, guild, n).await.unwrap();
        }
        let refused = save(pool, guild, 20).await.unwrap_err();
        assert!(matches!(refused, QuotaWriteError::Capacity(_)), "{refused}");

        let one = json!({"id": "5000", "channel_id": CHANNEL, "guild_id": guild.to_string()});
        receive(&bot, "MESSAGE_DELETE", one).await;
        let many = json!({
            "ids": ["5001", "5002", "77"], "channel_id": CHANNEL, "guild_id": guild.to_string()
        });
        receive(&bot, "MESSAGE_DELETE_BULK", many).await;

        let left: Vec<String> = (3..20).map(|n| format!("lfg-{n}")).collect();
        assert_eq!(open_posts(pool).await, left);
        // A click that was on its way gets an answer, and no edit is owed.
        let guild_id = guild.to_string();
        let click = lfg_store::signup_lfg(pool, &guild_id, "lfg-0", "tank", "501", NOW).await;
        assert_eq!(click.unwrap(), SignupOutcome::Closed);
        let owed = lfg_store::get_lfg_close_refresh(pool, &guild_id, "lfg-0").await;
        assert!(!owed.unwrap().unwrap().pending);
        save(pool, guild, 20).await.expect("a new group fits again");
        db.close().await.expect("drop only the owned test database");
    }
}

#[tokio::test]
async fn other_deleted_messages_close_nothing() {
    let db = database().await;
    let pool = db.pool();
    save(pool, GUILD, 0).await.unwrap();
    let guild = GUILD.to_string();
    let on = bot(pool, GUILD, InteractionRouter::new(gates(false, true)));
    for data in [
        json!({"id": "77", "channel_id": CHANNEL, "guild_id": guild}),
        json!({"id": "5000", "channel_id": "4444", "guild_id": guild}),
        json!({"id": "5000", "channel_id": CHANNEL, "guild_id": "9999"}),
        json!({"id": "5000", "channel_id": CHANNEL}),
    ] {
        receive(&on, "MESSAGE_DELETE", data).await;
        assert_eq!(open_posts(pool).await, ["lfg-0"]);
    }
    let off = bot(pool, GUILD, InteractionRouter::new(gates(false, false)));
    let post = json!({"id": "5000", "channel_id": CHANNEL, "guild_id": guild});
    receive(&off, "MESSAGE_DELETE", post).await;
    assert_eq!(open_posts(pool).await, ["lfg-0"]);
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn deletion_burst_closes_post_without_starving_messages() {
    let db = database().await;
    let pool = db.pool();
    let bot = {
        let discord = Some("http://127.0.0.1:9".to_owned());
        let executor =
            ActionExecutor::with_proxy("lfg-deleted-message".to_owned(), discord).unwrap();
        CommandRuntime::new(
            pool.clone(),
            executor,
            InteractionRouter::new(gates(true, true)),
            GUILD,
            true,
        )
    };
    save(pool, GUILD, 0).await.unwrap();
    let guild = GUILD.to_string();
    for id in 9000..9100 {
        let frame = json!({"id": id.to_string(), "channel_id": CHANNEL, "guild_id": guild});
        let ev = parse_event("MESSAGE_DELETE", frame);
        assert!(admit(&bot, &ev), "deletion {id} refused");
    }
    let post = parse_event(
        "MESSAGE_DELETE",
        json!({"id": "5000", "channel_id": CHANNEL, "guild_id": guild}),
    );
    assert!(admit(&bot, &post), "LFG post deletion refused");
    assert!(
        admit(&bot, &member_message(8000, GUILD)),
        "member MESSAGE_CREATE refused"
    );
    assert_eq!(bot.dispatch_drops_total(LANE_MESSAGES), 0);
    assert_eq!(bot.dispatch_drops_total(LANE_LFG_DELETES), 0);
    let idle = || (0..DISPATCH_LIMITS.len()).all(|lane| bot.lane_in_flight(lane) == 0);
    wait_for_timeout(idle, "burst drained", Duration::from_secs(20)).await;
    assert!(open_posts(pool).await.is_empty());
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn locked_lfg_posts_does_not_starve_message_lane() {
    let db = database().await;
    let pool = db.pool();
    let bot = {
        let discord = Some("http://127.0.0.1:9".to_owned());
        let executor =
            ActionExecutor::with_proxy("lfg-deleted-message".to_owned(), discord).unwrap();
        CommandRuntime::new(
            pool.clone(),
            executor,
            InteractionRouter::new(gates(true, true)),
            GUILD,
            true,
        )
    };
    save(pool, GUILD, 0).await.unwrap();
    let locker = db.independent_pool().await.expect("locker");
    let mut lock_tx = locker.begin().await.expect("lock tx");
    sqlx::query("LOCK TABLE lfg_posts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock_tx)
        .await
        .expect("lock lfg_posts");

    let guild = GUILD.to_string();
    for id in 9000..9039 {
        let frame = json!({"id": id.to_string(), "channel_id": CHANNEL, "guild_id": guild});
        let ev = parse_event("MESSAGE_DELETE", frame);
        assert!(admit(&bot, &ev), "deletion {id} refused");
    }
    let post = parse_event(
        "MESSAGE_DELETE",
        json!({"id": "5000", "channel_id": CHANNEL, "guild_id": guild}),
    );
    assert!(admit(&bot, &post), "LFG post deletion refused");

    wait_for_timeout(
        || bot.lane_in_flight(LANE_LFG_DELETES) == 1,
        "delete drainer started",
        Duration::from_secs(5),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(bot.lane_in_flight(LANE_MESSAGES), 0);

    assert!(
        admit(&bot, &member_message(8001, GUILD)),
        "member MESSAGE_CREATE refused while lfg_posts locked"
    );
    wait_for_timeout(
        || bot.lane_in_flight(LANE_MESSAGES) == 0,
        "member MESSAGE_CREATE completed while lfg_posts locked",
        Duration::from_secs(5),
    )
    .await;

    lock_tx.rollback().await.expect("release lock");
    let idle = || (0..DISPATCH_LIMITS.len()).all(|lane| bot.lane_in_flight(lane) == 0);
    wait_for_timeout(idle, "delete drainer finished", Duration::from_secs(20)).await;
    assert!(open_posts(pool).await.is_empty());
    locker.close().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn deletion_waits_for_creation_and_signup_and_drains_after_disconnect() {
    let db = database().await;
    let pool = db.pool();
    let bot = bot(pool, GUILD, InteractionRouter::new(gates(false, true)));
    let guild = GUILD.to_string();
    for n in 0..3 {
        save(pool, GUILD, n).await.unwrap();
    }
    sqlx::query("UPDATE lfg_posts SET message_id = NULL WHERE id = 'lfg-0'")
        .execute(pool)
        .await
        .unwrap();
    let mut creator = pool.begin().await.unwrap();
    let mut signup = pool.begin().await.unwrap();
    for (tx, key) in [
        (&mut creator, format!("lfg-runtime:{guild}:lfg-0")),
        (&mut signup, format!("lfg:{guild}:lfg-1")),
    ] {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut **tx)
            .await
            .unwrap();
    }
    let deletion = |id: &str| {
        parse_event(
            "MESSAGE_DELETE",
            json!({"id": id, "guild_id": guild, "channel_id": CHANNEL}),
        )
    };
    let waiting = || async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_locks WHERE locktype = 'advisory'
                    AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
            ).fetch_one(pool).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("deletion reaches the lock");
    };
    assert!(admit(&bot, &deletion("5000")));
    waiting().await;
    lfg_store::save_lfg_message_id(pool, &guild, "lfg-0", "5000")
        .await
        .unwrap();
    assert!(admit(&bot, &deletion("5001")));
    creator.commit().await.unwrap();
    waiting().await;
    assert_eq!(open_posts(pool).await, ["lfg-1", "lfg-2"]);
    assert!(admit(&bot, &deletion("5002")));
    drop(bot.dispatch_guard());
    assert!(!admit(&bot, &deletion("5002")));
    signup.commit().await.unwrap();
    wait_for_timeout(
        || bot.lane_in_flight(LANE_LFG_DELETES) == 0,
        "queued deletion after disconnect",
        Duration::from_secs(10),
    )
    .await;
    assert!(open_posts(pool).await.is_empty());
    assert_eq!(
        lfg_store::close_deleted_lfg_posts(
            pool,
            &guild,
            CHANNEL,
            &["5000".to_owned(), "5001".to_owned()],
            NOW
        )
        .await
        .unwrap(),
        0
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn deleted_post_lookup_uses_partial_open_index_over_closed_history() {
    let db = database().await;
    let pool = db.pool();
    for n in 0..20 {
        save(pool, GUILD, n).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO lfg_posts
             (id, guild_id, channel_id, message_id, title, starts_at, status,
              created_by, created_at, closed_at)
         SELECT 'closed-' || g, $1, $2, (100000 + g)::text, 'Old ' || g,
                $3::timestamptz, 'closed', '77', $3::timestamptz, $3::timestamptz
         FROM generate_series(1, 20000) AS g",
    )
    .bind(GUILD.to_string())
    .bind(CHANNEL)
    .bind(NOW)
    .execute(pool)
    .await
    .expect("seed closed history");
    sqlx::query("ANALYZE lfg_posts")
        .execute(pool)
        .await
        .expect("analyze lfg_posts");

    let rows: Vec<String> = sqlx::query_scalar(
        "EXPLAIN (FORMAT TEXT)
         SELECT id FROM lfg_posts
          WHERE guild_id = $1 AND channel_id = $2 AND status = 'open'
            AND (message_id IS NULL OR message_id = ANY($3))
          ORDER BY id",
    )
    .bind(GUILD.to_string())
    .bind(CHANNEL)
    .bind(vec!["5000".to_owned()])
    .fetch_all(pool)
    .await
    .expect("explain");
    let plan = rows.join("\n");
    assert!(
        plan.contains("idx_lfg_posts_open_message"),
        "expected partial open-message index in plan:\n{plan}"
    );
    assert!(
        !plan.contains("Seq Scan"),
        "unexpected Seq Scan in plan:\n{plan}"
    );

    let closed = lfg_store::close_deleted_lfg_posts(
        pool,
        &GUILD.to_string(),
        CHANNEL,
        &["5000".to_owned()],
        NOW,
    )
    .await
    .expect("close deleted post");
    assert_eq!(closed, 1);
    db.close().await.expect("drop only the owned test database");
}
