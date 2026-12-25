//! Somebody deletes the message of an LFG post. The events are gateway frames, and the
//! bot and its database are the real ones. Discord is never called.

use super::{gates, wait_for_timeout, CommandRuntime, GUILD};
use crate::command_runtime::DISPATCH_LIMITS;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use twilight_gateway::{Event, EventTypeFlags};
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

/// Hands the bot a frame as the gateway does and waits until it is handled.
async fn receive(bot: &Arc<CommandRuntime>, kind: &str, data: Value) {
    let frame = json!({"op": 0, "s": 1, "t": kind, "d": data}).to_string();
    let event = twilight_gateway::parse(frame, EventTypeFlags::all());
    bot.dispatch_remaining(&Event::from(event.unwrap().unwrap()));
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
