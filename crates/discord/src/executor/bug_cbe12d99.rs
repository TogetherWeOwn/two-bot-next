use super::ActionExecutor;
use crate::test_clock::{stall_watchdog, ClockHold, STALL_GRACE};
use crate::test_wire::{MockRest, ScriptedResponse};
use std::{sync::Arc, time::Duration};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};

// Hold virtual time during loopback I/O so only the executor's retry advances it.
#[derive(Debug)]
struct TimedAdmission(TokenKey);

impl SendAdmission for TimedAdmission {
    fn token_key(&self) -> &TokenKey {
        &self.0
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async { Ok(AdmissionPermit::new(Box::new(ClockHold::start().await))) })
    }
}

impl SendCompletion for ClockHold {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn identity_retry(seconds: f64) -> Duration {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let identity = serde_json::json!({"id": "4444", "bot": true});
    let mock = MockRest::start(
        vec![
            ScriptedResponse::rate_limited(seconds, "2"),
            ScriptedResponse::json(200, identity.clone()),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let token = "fixture-identity-token";
    let executor = ActionExecutor::with_admission(
        token.to_owned(),
        Some(mock.origin()),
        Arc::new(TimedAdmission(TokenKey::for_bot_token(token).unwrap())),
    )
    .unwrap();
    let response = stall_watchdog(STALL_GRACE, executor.get_json("/users/@me"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, Some(identity));
    let requests = mock.requests();
    mock.shutdown().await;
    assert_eq!(requests.len(), 2);
    requests[1]
        .received_at
        .duration_since(requests[0].received_at)
}

#[tokio::test(start_paused = true)]
async fn control_identity_read_retries_after_2006_ms_plus_250_ms() {
    assert_eq!(identity_retry(2.006).await, Duration::from_millis(2256));
}

/// bug cbe12d99: The bot should retry the identity read after 2257 ms when Discord asks for 2.007 seconds.
#[tokio::test(start_paused = true)]
async fn bug_cbe12d99_identity_read_retries_after_2007_ms_plus_250_ms() {
    assert_eq!(
        identity_retry(2.007).await,
        Duration::from_millis(2257),
        "bug cbe12d99"
    );
}
