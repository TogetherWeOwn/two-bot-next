//! Builder pin for the countdown job under a limit on the whole bot.
//!
//! Such a limit pauses every call of the process, so this test has its own
//! program. `giveaway_recovery_pins.rs` covers a limit on one channel.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use two_bot_core::{
    giveaway_store::{self, NewGiveaway},
    send_admission::PgSendAdmission,
};
use two_bot_discord::{giveaway::GiveawayRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const LIMIT: Duration = Duration::from_secs(14);

/// Nothing is sent during the limit. A call waits five seconds before it gives up.
/// Members can't enter while an edit waits, so only one may do that per tick. That
/// edit is lost. The others are sent once after the limit.
#[tokio::test]
async fn a_global_limit_costs_one_countdown_edit_per_tick() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("skipped giveaway global limit pin: TWO_TEST_DATABASE_URL not set");
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create guarded disposable test database");
    let unlimited = AtomicBool::new(false);
    let mock = MockRest::with_responder(move |request: &RestRequest| {
        let history = request.method == "GET" && request.path.contains("/channels/");
        if history && !unlimited.swap(true, Ordering::SeqCst) {
            let mut limited = ScriptedResponse::rate_limited(LIMIT.as_secs_f64(), "14");
            limited.body = json!({"retry_after": LIMIT.as_secs_f64(), "global": true})
                .to_string()
                .into_bytes();
            let global = ("x-ratelimit-global".to_owned(), "true".to_owned());
            limited.headers.push(global);
            return limited;
        }
        if history {
            return ScriptedResponse::json(200, json!([]));
        }
        ScriptedResponse::json(200, json!({"id": "99", "bot": true}))
    })
    .await;

    let now = time::OffsetDateTime::now_utc();
    for (id, message) in [("1", "pending"), ("2", "702"), ("3", "703"), ("4", "704")] {
        let giveaway = NewGiveaway {
            guild_id: GUILD.into(),
            id: id.into(),
            prize: "Made up".into(),
            channel_id: CHANNEL.into(),
            message_id: message.into(),
            created_by: "1550102030405060811".into(),
            winners_count: 1,
            ends_at: now + time::Duration::minutes(90),
            requirements_json: json!({}),
            max_entries: 10,
            draw_nonce: two_bot_core::giveaway::mint_draw_nonce(),
            created_at: now - time::Duration::minutes(3),
        };
        let row = giveaway_store::create_admitted(db.pool(), &giveaway).await;
        assert!(row.expect("save giveaway").is_some());
    }
    let lane = PgSendAdmission::new(db.pool().clone(), "mock-token").unwrap();
    let rest = ActionExecutor::with_admission(
        "mock-token".to_owned(),
        Some(mock.origin()),
        Arc::new(lane),
    )
    .unwrap();
    let giveaways = GiveawayRuntime::new(db.pool().clone(), rest);

    let limited = giveaways.refresh(GUILD).await;
    assert!(limited.is_err(), "the search gets the limit");
    let limited_at = tokio::time::Instant::now();
    let sent = mock.requests().len();
    sqlx::query("UPDATE giveaways SET ends_at = now() + interval '50 minutes'")
        .execute(db.pool())
        .await
        .expect("make every edit due");
    let waited = giveaways.refresh(GUILD).await;
    assert!(waited.is_err(), "the job reports the edit that waited");
    let took = limited_at.elapsed();
    assert!(
        took < Duration::from_millis(12_500),
        "one edit and the search waited: {took:?}"
    );
    tokio::time::sleep_until(limited_at + LIMIT).await;
    for _ in 0..3 {
        let after = giveaways.refresh(GUILD).await;
        assert!(after.is_ok(), "after the limit: {after:?}");
    }

    let requests = &mock.requests()[sent..];
    let early = requests
        .iter()
        .filter(|request| request.received_at < limited_at + LIMIT - Duration::from_millis(500));
    assert_eq!(early.count(), 0, "nothing is sent during the limit");
    let edits_of = |message: &str| {
        let edits = requests
            .iter()
            .filter(|request| request.method == "PATCH" && request.path.ends_with(message));
        edits.count()
    };
    assert!(edits_of("702") <= 1, "edits of 702");
    for message in ["703", "704"] {
        assert_eq!(edits_of(message), 1, "edits of {message}");
    }
    db.close().await.expect("drop test database");
}
