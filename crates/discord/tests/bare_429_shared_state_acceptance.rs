//! Acceptance: a bare 429 — `Retry-After` only, with no `X-RateLimit-*`
//! bucket headers and no `retry_after`/`global`/`scope` body signal — still
//! teaches the shared guard state, so every executor sharing the guard waits
//! out the same route deadline instead of spending another wire request to
//! relearn it.
//!
//! Contract under test:
//! - A 429 with `Retry-After`-only installs
//!   `max(existing, observed_at + retry_after + 250 ms pad)` in shared guard
//!   state for its route, never shortening an existing deadline.
//! - Two workers against a `[429 Retry-After: 2, 200]` script produce
//!   exactly 2 wire requests with a gap of at least 1.9 s.
//! - The knowledge is route-scoped: it must not become a global pause.
//! - Single-worker retries and the full-header bucket path are unchanged.
#[allow(dead_code)]
mod common;

use std::{sync::Arc, task::Poll, time::Duration};
use tokio::time::Instant;
use two_bot_discord::ratelimit_guard::RateLimitGuard;

const ROUTE: &str = "GET /guilds/2222/members";
const OTHER_ROUTE: &str = "GET /channels/4444/messages";

fn guard() -> Arc<RateLimitGuard> {
    Arc::new(RateLimitGuard::new(Default::default()).unwrap())
}

fn bare_headers(retry_after: &str) -> http::HeaderMap {
    http::HeaderMap::from_iter([(
        http::header::HeaderName::from_static("retry-after"),
        http::HeaderValue::from_str(retry_after).unwrap(),
    )])
}

#[tokio::test(start_paused = true)]
async fn bare_retry_after_gates_only_its_own_route() {
    // At t=0 the deadline is 800 + 250 = 1050 ms. At t=400, a 100 ms
    // Retry-After must preserve it; an 800 ms retry extends it to 1450 ms.
    for (second_retry_after, deadline_ms) in [("0.1", 1_050), ("0.8", 1_450)] {
        let guard = guard();
        let peer = Arc::clone(&guard);
        guard.observe_bucket(ROUTE, &bare_headers("0.8"));
        let started = Instant::now();
        peer.admit_route(OTHER_ROUTE, false).await.unwrap();
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "a bare 429 on one route stalled an unrelated route"
        );

        tokio::time::advance(Duration::from_millis(400)).await;
        guard.observe_bucket(ROUTE, &bare_headers(second_retry_after));

        let admission = peer.admit_route(ROUTE, false);
        tokio::pin!(admission);
        assert_eq!(futures_util::poll!(&mut admission), Poll::Pending);
        tokio::time::advance(Duration::from_millis(deadline_ms - 401)).await;
        assert_eq!(
            futures_util::poll!(&mut admission),
            Poll::Pending,
            "Retry-After {second_retry_after} released before {deadline_ms} ms"
        );
        // Cross the deadline by 1 ms to allow for timer tick rounding.
        tokio::time::advance(Duration::from_millis(2)).await;
        assert_eq!(
            futures_util::poll!(&mut admission),
            Poll::Ready(Ok(())),
            "Retry-After {second_retry_after} did not release at {deadline_ms} ms"
        );
    }
}
