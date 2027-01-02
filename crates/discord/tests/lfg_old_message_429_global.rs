//! Regression test for #3901: a global 429 that also carries Discord code
//! 30046 must still install a strict token-wide hold (indefinite when untimed).
//! Isolated in its own binary because a global 429 pauses the shared process
//! rate-limit guard (matching `giveaway_global_limit_pins.rs`).
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::json;
use std::sync::Arc;
use two_bot_core::send_admission::{AdmissionError, PgSendAdmission, SendAdmission};
use two_bot_discord::ActionExecutor;
use two_bot_testsupport::TestDatabase;

const CHANNEL: &str = "4444";

#[tokio::test]
async fn global_429_with_code_30046_still_holds_token_indefinitely_when_untimed() {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("disposable test bootstrap required; no skip");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated disposable database");
    let rest = MockRest::with_responder(|_| {
        ScriptedResponse::json(429, json!({"code": 30046, "scope": "global"}))
    })
    .await;

    let token = "offline-30046-global-untimed";
    let admission = Arc::new(PgSendAdmission::new(db.pool().clone(), token).expect("admission"));
    let exec = ActionExecutor::with_admission(token.into(), Some(rest.origin()), admission.clone())
        .expect("executor");
    let _ = exec
        .edit_message_for_close_refresh(CHANNEL, "5001", "closed", &[])
        .await;
    assert_eq!(
        admission.admit().await.err(),
        Some(AdmissionError::Blocked),
        "global 429 must still hold token admission"
    );
    let indefinite: bool =
        sqlx::query_scalar("SELECT indefinite FROM public.discord_send_admission LIMIT 1")
            .fetch_one(db.pool())
            .await
            .expect("admission row");
    assert!(
        indefinite,
        "untimed global 429 carrying 30046 must still hold indefinitely"
    );

    rest.shutdown().await;
    drop(exec);
    db.close().await.expect("teardown");
}
