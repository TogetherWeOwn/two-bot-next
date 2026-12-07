//! Private route on the existing listener; the Worker gates off-container scrapes.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Once, OnceLock, RwLock,
};

use axum::{http::header, routing::get, Router};
use sqlx::PgPool;
use two_bot_core::metrics;

// Match the Worker's metrics proxy cap. Allowlisted command outcomes can
// push a populated scrape past 64 KiB. The cardinality and populated-byte
// budget tests independently guard exposition growth.
#[cfg(test)]
pub(crate) const MAX_TEST_SCRAPE_BYTES: usize = 128 * 1024;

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

fn install_replace(slot: &RwLock<Option<PgPool>>, pool: PgPool) {
    *slot
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pool);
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

/// Explicit escape hatch for deliberate replacement (tests, future reconnect
/// flows). The sole production caller (`main.rs`) stays on `register_pool`.
/// No production caller yet; kept as the documented replacement path.
#[allow(dead_code)]
pub(crate) fn replace_pool(pool: PgPool) {
    install_replace(pool_slot(), pool);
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

async fn scrape(
    axum::extract::RawQuery(query): axum::extract::RawQuery,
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
