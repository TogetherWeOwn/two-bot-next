//! Global guard acceptance against the existing local Discord REST double.
#[allow(dead_code)]
mod common;
#[allow(dead_code)]
#[path = "../src/test_clock.rs"]
mod test_clock;

use common::{MockRest, ScriptedResponse};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseType};
use two_bot_core::audit::delivery_nonce;
use two_bot_discord::{
    ratelimit_guard::{GuardConfig, GuardError, RateLimitGuard},
    ActionExecutor, DiscordError,
};

fn executor(mock: &MockRest, guard: &Arc<RateLimitGuard>) -> ActionExecutor {
    ActionExecutor::with_proxy_and_guard(
        "guard-fixture-token".to_owned(),
        Some(mock.origin()),
        guard.clone(),
    )
    .unwrap()
}

#[tokio::test]
async fn audit_global_admission_precedes_the_late_authorization() {
    use two_bot_core::audit_mirror::AuditMirror;

    let mock = MockRest::start(
        vec![],
        ScriptedResponse::json(200, serde_json::json!({"id": "640"})),
    )
    .await;
    let guard = Arc::new(RateLimitGuard::new(Default::default()).unwrap());
    let exec = executor(&mock, &guard);
    let nonce = delivery_nonce(&mock.origin());
    // Anchor before observing the pause: the guard sets its deadline at
    // observation time plus 0.4 s and the 250 ms pad, and admission only
    // returns at or after that deadline, so authorization (which runs after
    // admission) lands at least 650 ms after this anchor. Anchoring after
    // `observe_global` instead subtracted any scheduling gap between the two
    // lines from the measured wait, so a gap over 50 ms made the 600 ms floor
    // unsatisfiable even though admission honored the full pause. Delays
    // after this anchor can only push observation and authorization later.
    let started = Instant::now();
    guard.observe_global(Some(0.4));
    let result = exec
        .post_mirror_checked("4444", "audit test", &nonce, async {
            assert!(started.elapsed() >= Duration::from_millis(600));
            assert_eq!(guard.snapshot().global_pause_remaining, Duration::ZERO);
            Ok::<(), ()>(())
        })
        .await;
    assert_eq!(result, Ok(Ok("640".to_owned())));
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn audit_guard_closure_during_authorization_refuses_without_waiting_or_dispatch() {
    use two_bot_core::audit_mirror::{AuditMirror, MirrorError};

    for restriction in ["global", "breaker", "token"] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
        let guard = Arc::new(
            RateLimitGuard::new(GuardConfig {
                invalid_request_threshold: 1,
                ..Default::default()
            })
            .unwrap(),
        );
        let exec = executor(&mock, &guard);
        let nonce = delivery_nonce(&mock.origin());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            exec.post_mirror_checked("4444", "audit test", &nonce, async {
                match restriction {
                    "global" => guard.observe_global(Some(600.0)),
                    "breaker" => guard.observe_status(403, true),
                    "token" => guard.observe_status(401, true),
                    _ => unreachable!(),
                }
                Ok::<(), ()>(())
            }),
        )
        .await
        .expect("no admission sleep is allowed after authorization")
        .unwrap();
        assert!(matches!(result, Err(MirrorError::Rejected(_))));
        assert_eq!(mock.requests().len(), 0);
        assert_eq!(exec.requests(), 0);
        assert_eq!(guard.snapshot().rejected_requests_total, 1);
        mock.shutdown().await;
    }
}

async fn ban(executor: &ActionExecutor) -> Result<(), DiscordError> {
    executor.ban("2222", "3333", "guard test").await
}

fn pong() -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::Pong,
        data: None,
    }
}

#[tokio::test]
async fn callback_401_is_not_bot_token_failure_and_ack_is_essential() {
    let mock = MockRest::start(
        vec![ScriptedResponse::status(401)],
        ScriptedResponse::status(204),
    )
    .await;
    let guard = Arc::new(
        RateLimitGuard::new(GuardConfig {
            invalid_request_threshold: 1,
            ..Default::default()
        })
        .unwrap(),
    );
    let first = executor(&mock, &guard);
    assert!(matches!(
        first
            .answer_interaction(1234, "callback-fixture-token", &pong())
            .await,
        Err(DiscordError::Rejected(_))
    ));
    assert!(!guard.snapshot().token_invalid);
    assert!(guard.snapshot().breaker_open);
    assert_eq!(
        ban(&first).await,
        Err(DiscordError::Guard(GuardError::CircuitOpen))
    );
    first
        .answer_interaction(1234, "callback-fixture-token", &pong())
        .await
        .unwrap();
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
}

// Global-pause cap acceptance: a global pause learned from a 429 with no
// usable timing stays fail-closed but is bounded at `min(window, 60 s)`
// instead of a full budget window, and an HTTP-date `Retry-After` is parsed
// as usable timing before that fallback applies. Well-formed global 429s
// keep their exact waits (timing + the 250 ms pad), however long they are.

/// The bound for a global pause with no usable timing.
const CAP: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn missing_global_timing_fails_closed_but_is_capped_at_sixty_seconds() {
    // The default window is 600 s; every unusable timing shape must land
    // on the 60 s cap, not on the window, and never on zero (fail-closed).
    for timing in [
        None,
        Some(-1.0),
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(f64::NEG_INFINITY),
        Some(1e100),
    ] {
        let guard = RateLimitGuard::new(GuardConfig::default()).unwrap();
        guard.observe_global(timing);
        assert_eq!(
            guard.snapshot().global_pause_remaining,
            CAP,
            "timing {timing:?} must fail closed at the cap"
        );
        assert_eq!(guard.snapshot().global_pauses_total, 1);
    }
}
