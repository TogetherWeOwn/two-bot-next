//! Private route on the existing listener; the Worker gates off-container scrapes.

use std::{
    io::Write as _,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Once, OnceLock, RwLock,
    },
};

use axum::{
    extract::RawQuery,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
    routing::get,
    Json, Router,
};
use sqlx::PgPool;
use two_bot_core::{backup::dump_file, metrics};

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
    request: HeaderMap,
) -> Response {
    let body = if query.as_deref() == Some("view=event-store") {
        crate::event_store_metrics::exposition()
    } else {
        metrics::global().render_with_rest_guard(pool_sample(), guard.snapshot().into())
    };
    let gzipped = request
        .get(header::ACCEPT_ENCODING)
        .and_then(|accepted| accepted.to_str().ok())
        .filter(|accepted| accepted.split(',').any(|coding| coding.trim() == "gzip"))
        .and_then(|_| gzip(body.as_bytes()).ok());
    let headers = [
        (header::CONTENT_TYPE, metrics::CONTENT_TYPE),
        (header::CACHE_CONTROL, "no-store"),
        (header::VARY, "accept-encoding"),
    ];
    match gzipped {
        Some(body) => (headers, [(header::CONTENT_ENCODING, "gzip")], body).into_response(),
        None => (headers, body).into_response(),
    }
}

fn gzip(body: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = dump_file::new_encoder();
    encoder.write_all(body)?;
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt as _;

    use super::*;

    async fn scrape_with(accept_encoding: Option<&str>) -> (HeaderMap, Vec<u8>) {
        let app = router_with_guard(two_bot_discord::ratelimit_guard::process_guard());
        let mut request = Request::get("/metrics");
        if let Some(value) = accept_encoding {
            request = request.header(header::ACCEPT_ENCODING, value);
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), metrics::MAX_SCRAPE_BYTES)
            .await
            .unwrap();
        (headers, body.to_vec())
    }

    #[tokio::test]
    async fn a_gzip_scrape_carries_the_whole_page_in_a_fraction_of_the_bytes() {
        let (plain_headers, plain) = scrape_with(None).await;
        assert!(plain_headers.get(header::CONTENT_ENCODING).is_none());

        for accept in ["gzip", "br, gzip"] {
            let (headers, packed) = scrape_with(Some(accept)).await;
            assert_eq!(headers[header::CONTENT_ENCODING], "gzip", "{accept}");
            assert_eq!(headers[header::CONTENT_TYPE], metrics::CONTENT_TYPE);
            assert!(packed.starts_with(&[0x1f, 0x8b]), "{accept}: not gzip");
            assert!(packed.len() * 5 < plain.len(), "{accept}: {}", packed.len());
            let unpacked_len = u32::from_le_bytes(*packed.last_chunk().unwrap()) as usize;
            assert!(
                unpacked_len.abs_diff(plain.len()) * 10 < plain.len(),
                "{accept}: {unpacked_len} of {} bytes",
                plain.len()
            );
        }
    }

    #[tokio::test]
    async fn a_scrape_stays_plain_for_a_caller_that_does_not_accept_gzip() {
        for accept in ["identity", "gzip;q=0"] {
            let (headers, body) = scrape_with(Some(accept)).await;
            assert!(headers.get(header::CONTENT_ENCODING).is_none(), "{accept}");
            assert!(std::str::from_utf8(&body).is_ok(), "{accept}");
        }
    }

    /// The Worker must be able to tell "nobody was late" from "nobody can say".
    #[tokio::test]
    async fn deletion_reviews_are_refused_without_a_database() {
        let refused = deletion_reviews(RawQuery(None)).await;
        assert_eq!(refused.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
