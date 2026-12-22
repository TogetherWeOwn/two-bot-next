//! Fix e3a30b7d1 (#1419): backfill requests stay spaced apart when several of them wake up late.
//! The old code released every overdue request at once.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use two_bot_discord::ratelimit_guard::{GuardConfig, RateLimitGuard, GLOBAL_MIN_INTERVAL};

#[tokio::test(start_paused = true)]
async fn requests_that_wake_late_are_still_spaced_apart() {
    for late in [0, 50, 1_000, 60_000] {
        let guard = Arc::new(RateLimitGuard::new(GuardConfig::default()).expect("a valid guard"));
        let requests: Vec<_> = (0..6)
            .map(|request| {
                let guard = Arc::clone(&guard);
                tokio::spawn(async move {
                    guard
                        .admit_route(&format!("GET /{request}"), false)
                        .await
                        .expect("admitted");
                    Instant::now()
                })
            })
            .collect();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(late)).await;
        let mut sent = Vec::new();
        for request in requests {
            sent.push(request.await.expect("a finished request"));
        }
        sent.sort();
        for pair in sent.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= GLOBAL_MIN_INTERVAL,
                "{gap:?} between two requests that woke {late} ms late"
            );
        }
    }
}
