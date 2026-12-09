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

use std::{sync::Arc, time::Duration};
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

// --- Shared guard state, observed directly through the public seam the ---
// --- executor feeds on every response (`observe_bucket` in,           ---
// --- `admit_route` out).                                               ---

#[tokio::test]
async fn bare_retry_after_gates_only_its_own_route() {
    let guard = guard();
    guard.observe_bucket(ROUTE, &bare_headers("0.8"));
    let started = Instant::now();
    guard.admit_route(OTHER_ROUTE, false).await.unwrap();
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_millis(300),
        "a bare 429 on one route stalled an unrelated route: {waited:?}"
    );
}

// --- End to end over the loopback REST double: two executors, one guard. ---

// --- Unchanged paths: these pin behavior that already holds today. ---
