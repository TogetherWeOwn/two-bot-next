//! Private route on the existing listener; the Worker gates off-container scrapes.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Once, OnceLock, RwLock,
};

use axum::{
    extract::RawQuery,
    http::{header, StatusCode},
    routing::get,
    Json, Router,
};
use sqlx::PgPool;
use two_bot_core::metrics;

#[cfg(test)]
pub(crate) const MAX_TEST_SCRAPE_BYTES: usize = 128 * 1024;

/// Less than the Worker waits.
const REVIEWS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn pool_slot() -> &'static RwLock<Option<PgPool>> {
    static POOL: OnceLock<RwLock<Option<PgPool>>> = OnceLock::new();
    POOL.get_or_init(|| RwLock::new(None))
}

/// Rejected duplicate `register_pool` calls observed since boot. In-memory
/// only and never rendered into `/metrics` output, so repeated
/// misconfiguration costs O(1) memory and O(1) log lines.
static DUPLICATE_REGISTRATIONS: AtomicU64 = AtomicU64::new(0);
static DUPLICATE_WARNED: Once = Once::new();

fn try_install(slot: &RwLock<Option<PgPool>>, pool: PgPool) -> bool {
    let mut guard = slot
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_some() {
        return false;
    }
    *guard = Some(pool);
    true
}

/// First registration wins. A second call drops its handle without
/// re-pointing scrapes, counts the rejection in memory, and emits at most
/// one `tracing::warn` per process. Returns whether the pool was installed.
/// The rejected handle is dropped, never closed: `PgPool` clones share the
/// underlying pool, so closing could kill the live pool.
fn register_into(slot: &RwLock<Option<PgPool>>, pool: PgPool) -> bool {
    if try_install(slot, pool) {
        return true;
    }
    DUPLICATE_REGISTRATIONS.fetch_add(1, Ordering::Relaxed);
    DUPLICATE_WARNED.call_once(|| {
        tracing::warn!("metrics pool already registered; keeping first pool");
    });
    false
}

pub(crate) fn register_pool(pool: PgPool) -> bool {
    register_into(pool_slot(), pool)
}

/// In-memory rejection count for introspection, surfaced as the
/// top-level `duplicate_pool_registrations` field on `/ops/summary`.
/// Always present (zero on unconfigured boots), never null or absent.
pub(crate) fn duplicate_registration_count() -> u64 {
    DUPLICATE_REGISTRATIONS.load(Ordering::Relaxed)
}

pub(crate) fn router_with_guard(
    guard: Arc<two_bot_discord::ratelimit_guard::RateLimitGuard>,
) -> Router {
    Router::new()
        .route("/metrics", get(scrape))
        .route(
            "/ops/command-analytics",
            get(crate::command_analytics::scrape),
        )
        .route("/ops/deletion-reviews", get(deletion_reviews))
        .layer(axum::Extension(guard))
}

/// Pool bookkeeping for scrapes and the read-only `/ops` roll-ups.
/// SQLx exposes this without SQL or acquiring a connection.
/// https://docs.rs/sqlx/0.9.0/sqlx/struct.Pool.html#method.size
/// `None` while no pool is registered (unconfigured boot).
pub(crate) fn pool_sample() -> Option<(u32, usize, u32)> {
    pool_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map(|pool| {
            (
                pool.size(),
                pool.num_idle(),
                pool.options().get_max_connections(),
            )
        })
}

/// Not in `/metrics`: the Worker needs each missed deadline, not a count, and others read
/// the metrics too. It never proxies this path.
async fn deletion_reviews(
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<(String, String)>>, StatusCode> {
    let pool = pool_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let after = query
        .as_deref()
        .and_then(|query| query.strip_prefix("after="));
    let read = two_bot_cutover::retention::deletion_reviews(&pool, after);
    match tokio::time::timeout(REVIEWS_TIMEOUT, read).await {
        Ok(Ok(reviews)) => Ok(Json(reviews)),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn scrape(
    RawQuery(query): RawQuery,
    axum::Extension(guard): axum::Extension<Arc<two_bot_discord::ratelimit_guard::RateLimitGuard>>,
) -> ([(header::HeaderName, &'static str); 2], String) {
    let body = if query.as_deref() == Some("view=event-store") {
        crate::event_store_metrics::exposition()
    } else {
        metrics::global().render_with_rest_guard(pool_sample(), guard.snapshot().into())
    };
    (
        [
            (header::CONTENT_TYPE, metrics::CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Worker must be able to tell "nobody was late" from "nobody can say".
    #[tokio::test]
    async fn deletion_reviews_are_refused_without_a_database() {
        let refused = deletion_reviews(RawQuery(None)).await;
        assert_eq!(refused.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
