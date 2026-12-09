//! Private Twitch EventSub receiver (`POST /hooks/twitch`). Never merge this
//! router into the health socket. Verification (`twitch_eventsub::verify_delivery`)
//! precedes any JSON parsing; when `TWO_EVENTSUB_RELOAD_KEY` arms rotation, an
//! authenticated per-delivery refresh (`eventsub_refresh`) swaps the secret
//! before that verification, and any refresh failure refuses with retryable
//! 503. Known deterministic classification errors are
//! acknowledged with 2xx so Twitch does not retry them. Unknown/future errors
//! fail closed with retryable 503. A verified `stream.online` runs the
//! durable claim → send → settle flow (`stream_live_store::deliver_go_live`)
//! only when delivery dependencies were injected at bind time
//! (`eventsub_delivery`); with none, it is acknowledged without side
//! effects, so the route stays dark for posting until provisioning lands.
//!
//! Logging carries only scalar `event`/`status`/`error_class` plus the bounded
//! `message_type` (refusals), `reason` (revocation ack) and `error_variant`
//! (classify errors) scalars: no header values, challenge, body bytes or
//! query. Refusal and classify-error warns are sampled (first, then every
//! 64th process-wide) so hostile bursts count in counters, never per-request
//! logs. The callback path never reaches a
//! trace span (`server::TRACED_PATHS` must not list it; unknown paths render
//! as `[REDACTED]`).

use std::{
    future::IntoFuture,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch, Mutex, Semaphore},
    task::JoinSet,
};
use tracing::Instrument;
use two_bot_core::{
    eventsub_receiver_config::EventsubReceiverConfig,
    eventsub_refresh::{refresh_before_verify, RefreshVerifier},
    stream_live_store::deliver_go_live,
    twitch_eventsub::{
        classify, eventsub_error_label, verify_delivery, Delivery, DeliveryHeaders, EventSubError,
    },
};

use crate::eventsub_delivery::{post_metric_counts, DeliveryDeps};

/// Exact callback path; mirrors `wrangler/src/eventsub.ts` (`EVENTSUB_PATH`).
pub const EVENTSUB_PATH: &str = "/hooks/twitch";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_REQUESTS: usize = 32;
const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Headroom inside the supervisor's HTTP drain budget: the receiver reports
/// its own deadline exhaustion before `drain_http` fires. Mirrors the
/// internal-actions receiver's `SUPERVISOR_HEADROOM`.
const SUPERVISOR_HEADROOM: Duration = Duration::from_millis(500);

struct ReceiverState {
    /// The one live signing snapshot: seeded from the boot secret, swapped
    /// by armed refresh, and shared (by [`Arc`] clone) with the reconcile
    /// loop so creates always carry the secret verified here.
    secret: Arc<RwLock<two_bot_core::twitch_eventsub::WebhookSecret>>,
    /// No-restart rotation, armed only when the Operator provisioned
    /// `TWO_EVENTSUB_RELOAD_KEY`. `None` keeps the legacy startup-secret
    /// behavior: the snapshot below never changes after bind.
    reload: Option<RefreshVerifier>,
    capacity: Arc<Semaphore>,
    /// Receiver-owned delivery children. Completed joins are reaped on the
    /// next admission; active children remain joinable through shutdown.
    children: Mutex<JoinSet<()>>,
    /// Set under the child lock at shutdown so no child can race admission.
    draining: AtomicBool,
    /// The service shutdown watch, installed when `serve` starts. Admission
    /// reads the latch itself, so a request that finishes verifying after
    /// shutdown latches is refused even before `serve` closes admission.
    shutdown: OnceLock<watch::Receiver<bool>>,
    /// Go-live delivery dependencies, injected at bind time. `None` keeps
    /// verified notifications side-effect free (acknowledge only).
    delivery: Option<Arc<DeliveryDeps>>,
}

impl Drop for ReceiverState {
    fn drop(&mut self) {
        // If the enclosing service future is cancelled at its own deadline,
        // dropping JoinSet would abort uncertain sends. Keep children detached
        // instead; their started ledger claims remain the durable fence.
        self.children.get_mut().detach_all();
    }
}

impl ReceiverState {
    fn new(config: &EventsubReceiverConfig) -> Self {
        Self::with_delivery(config, None)
    }

    fn with_delivery(config: &EventsubReceiverConfig, delivery: Option<DeliveryDeps>) -> Self {
        Self {
            // Keep one atomic secret snapshot in the state; handlers never
            // re-read the environment or observe partially replaced material.
            secret: Arc::new(RwLock::new(config.secret().clone())),
            reload: config.reload_key().cloned().map(RefreshVerifier::new),
            capacity: Arc::new(Semaphore::new(MAX_REQUESTS)),
            children: Mutex::new(JoinSet::new()),
            draining: AtomicBool::new(false),
            shutdown: OnceLock::new(),
            delivery: delivery.map(Arc::new),
        }
    }

    /// Admission is closed once `serve` drains or the shared shutdown watch
    /// has latched, whichever this request observes first.
    fn admission_closed(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
            || self
                .shutdown
                .get()
                .is_some_and(|shutdown| *shutdown.borrow())
    }
}

/// Reports a delivery child that ends without completing (panic or
/// cancellation). It drops inside the child's own instrumented span, so the
/// warning carries that delivery's `request_id` and is emitted when the
/// child fails, not when a later admission or shutdown reaps its join.
struct ChildFailureReport {
    armed: bool,
}

impl Drop for ChildFailureReport {
    fn drop(&mut self) {
        if self.armed {
            report_child_failure(std::thread::panicking());
        }
    }
}

/// Bounded child-failure warning: only whether the child panicked or was
/// cancelled, never the join error or panic payload.
fn report_child_failure(panicked: bool) {
    tracing::warn!(
        event = "eventsub_receiver",
        msg = "eventsub_delivery_child_failed",
        panicked = panicked,
        cancelled = !panicked,
        "delivery child failed; durable claim fences retain uncertainty"
    );
}

/// Binding completes before any gateway/job task starts. Invalid enabled
/// configuration and bind failure are fatal; there is no health-only fallback.
pub struct BoundEventsubReceiver {
    listener: TcpListener,
    state: Arc<ReceiverState>,
}

/// Bind with optional go-live delivery dependencies: verified
/// notifications then run the durable ledger flow instead of ack-only.
/// Boot passes the production dependencies while delivery is enabled and
/// `None` while it stays dark. Binding completes before any gateway/job
/// task starts; invalid enabled configuration and bind failure are fatal.
pub async fn bind_with_delivery(
    config: EventsubReceiverConfig,
    delivery: Option<DeliveryDeps>,
) -> std::io::Result<BoundEventsubReceiver> {
    let listener = TcpListener::bind(config.listen_addr()).await?;
    let state = match delivery {
        Some(deps) => ReceiverState::with_delivery(&config, Some(deps)),
        None => ReceiverState::new(&config),
    };
    Ok(BoundEventsubReceiver {
        listener,
        state: Arc::new(state),
    })
}

impl BoundEventsubReceiver {
    /// The live signing snapshot this receiver verifies against (and swaps
    /// on armed refresh). The reconcile loop shares this handle so its
    /// creates always carry the current secret: one snapshot for both
    /// sides, never a split-brain copy.
    pub fn secret_snapshot(&self) -> Arc<RwLock<two_bot_core::twitch_eventsub::WebhookSecret>> {
        Arc::clone(&self.state.secret)
    }

    /// Shutdown budget shared by the Axum drain and the child join, armed
    /// when shutdown latches. It sits inside the supervisor's HTTP drain
    /// budget by [`SUPERVISOR_HEADROOM`], so the receiver reports (and runs
    /// its child-detach path) before the `drain_http` backstop fires —
    /// the same contract as the internal-actions receiver. Never the full
    /// service deadline: this future already runs inside the supervisor's
    /// HTTP drain, so a longer budget would be unreachable.
    fn shutdown_budget() -> Duration {
        crate::website_jobs::HTTP_DRAIN_TIMEOUT.saturating_sub(SUPERVISOR_HEADROOM)
    }

    /// Supervised alongside the public listener and the internal-actions
    /// receiver; first termination stops admission everywhere. Shutdown
    /// joins admitted children against [`Self::shutdown_budget`].
    pub async fn serve(self, shutdown: tokio::sync::watch::Receiver<bool>) -> std::io::Result<()> {
        // `serve` consumes the bound receiver, so this is the only install.
        let _ = self.state.shutdown.set(shutdown.clone());
        let server = axum::serve(self.listener, router(Arc::clone(&self.state)))
            .with_graceful_shutdown(crate::server::shutdown_requested(shutdown.clone()))
            .into_future();
        tokio::pin!(server);
        let deadline = tokio::select! {
            biased;
            _ = crate::server::shutdown_requested(shutdown.clone()) => {
                let deadline = tokio::time::Instant::now() + Self::shutdown_budget();
                Self::close_admission(&self.state).await;
                deadline
            }
            result = &mut server => {
                Self::close_admission(&self.state).await;
                let deadline = tokio::time::Instant::now() + Self::shutdown_budget();
                let joined = Self::join_children(&self.state, deadline).await;
                return match (result, joined) {
                    (Err(error), _) => Err(error),
                    (Ok(()), true) => Ok(()),
                    (Ok(()), false) => Err(std::io::Error::other("EventSub receiver shutdown deadline exceeded")),
                };
            }
        };

        let server_result = tokio::time::timeout_at(deadline, &mut server).await;
        let joined = Self::join_children(&self.state, deadline).await;
        match (server_result, joined) {
            (Ok(Ok(())), true) => Ok(()),
            (Ok(Err(error)), _) => Err(error),
            _ => {
                tracing::warn!(
                    event = "eventsub_receiver",
                    msg = "eventsub_receiver_drain_deadline",
                    "receiver shutdown deadline exhausted; unfinished delivery claims remain fenced"
                );
                Err(std::io::Error::other(
                    "EventSub receiver shutdown deadline exceeded",
                ))
            }
        }
    }

    async fn close_admission(state: &ReceiverState) {
        let _children = state.children.lock().await;
        state.draining.store(true, Ordering::SeqCst);
    }

    async fn join_children(state: &ReceiverState, deadline: tokio::time::Instant) -> bool {
        let mut children = state.children.lock().await;
        match tokio::time::timeout_at(deadline, async {
            // Each child reports its own failure (`ChildFailureReport`).
            while children.join_next().await.is_some() {}
        })
        .await
        {
            Ok(()) => true,
            Err(_) => {
                let pending = children.len();
                // Started sends have unknown external effects. Detach rather
                // than abort them; their durable started claims remain fenced.
                children.detach_all();
                tracing::warn!(
                    event = "eventsub_receiver",
                    msg = "eventsub_receiver_drain_deadline",
                    pending = pending,
                    "receiver shutdown deadline exhausted with delivery children unfinished"
                );
                false
            }
        }
    }
}

fn router(state: Arc<ReceiverState>) -> Router {
    // `any` lets the boundary give non-POSTs the same scalar envelope. No JSON
    // extractor or generic TraceLayer: neither request paths nor headers may log.
    Router::new()
        .route(EVENTSUB_PATH, any(handle))
        .fallback(not_found)
        .with_state(state)
}

fn now_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().try_into().unwrap_or(u64::MAX)
        })
}

fn now_ms_i64() -> i64 {
    i64::try_from(now_ms_u64()).unwrap_or(i64::MAX)
}

fn envelope(status: StatusCode, code: &str, retryable: bool, id: &str) -> Response {
    let body = Json(json!({
        "ok": false,
        "request_id": id,
        "error": {"code": code, "message": "request refused", "retryable": retryable},
    }));
    (status, body).into_response()
}

/// Bounded `message_type` scalar for refuse lines: the three Twitch types the
/// receiver handles, else `unknown`. Raw header values never reach a log
/// line, so a failed challenge separates from a malformed notification or
/// an edge probe in logs alone.
fn bounded_message_type(value: &str) -> &'static str {
    match value {
        "webhook_callback_verification" => "webhook_callback_verification",
        "notification" => "notification",
        "revocation" => "revocation",
        _ => "unknown",
    }
}

/// Refusal and classify-error warns are hostile-traffic signal, not
/// per-request logs: the process emits the first warn, then every 64th, so a
/// forgery burst is counted in counters while the sampled warn keeps the
/// bounded scalars visible. One process-wide counter covers both `refuse`
/// and `sampled_classify_warn` so concurrent hostile paths share one budget.
static REFUSAL_WARN_SAMPLE: AtomicU64 = AtomicU64::new(0);
const REFUSAL_WARN_SAMPLE_EVERY: u64 = 64;

fn sample_every_n(counter: u64) -> bool {
    counter.is_multiple_of(REFUSAL_WARN_SAMPLE_EVERY)
}

fn sampled_refusal_warn_emits() -> bool {
    sample_every_n(REFUSAL_WARN_SAMPLE.fetch_add(1, Ordering::Relaxed))
}

/// Sampled warn for a classify error: carries the bounded `error_variant`
/// label ([`eventsub_error_label`]) plus the outcome's `error_class`, so a
/// `BadSignature` rotation mismatch separates from clock-skew/misconfig
/// signal in logs alone. Classify-error arms answer through `envelope`/`ack`
/// directly and warn only here, so each error emits at most one sampled warn.
fn sampled_classify_warn(
    status: StatusCode,
    error_class: &'static str,
    error_variant: &'static str,
    message_type: &'static str,
) {
    if sampled_refusal_warn_emits() {
        tracing::warn!(
            event = "eventsub_receiver",
            status = status.as_u16(),
            error_class = error_class,
            error_variant = error_variant,
            message_type = message_type,
            "eventsub delivery classification failed"
        );
    }
}

fn refuse(
    state: &ReceiverState,
    status: StatusCode,
    code: &str,
    retryable: bool,
    id: &str,
    message_type: &'static str,
) -> Response {
    let _ = state;
    if sampled_refusal_warn_emits() {
        tracing::warn!(
            event = "eventsub_receiver",
            status = status.as_u16(),
            error_class = code,
            message_type = message_type,
            "eventsub delivery refused"
        );
    }
    envelope(status, code, retryable, id)
}

fn ack(id: &str) -> Response {
    (StatusCode::OK, Json(json!({"ok": true, "request_id": id}))).into_response()
}

async fn not_found(State(state): State<Arc<ReceiverState>>, request: Request) -> Response {
    // Honor the Worker's `x-request-id` when it has a generated shape, so one
    // id joins the Worker, Durable Object and container logs.
    let id = crate::logging::incoming_request_id(request.headers());
    let span = crate::logging::request_span(&id);
    async move {
        refuse(
            &state,
            StatusCode::NOT_FOUND,
            "not_found",
            false,
            &id,
            "unknown",
        )
    }
    .instrument(span)
    .await
}

async fn handle(State(state): State<Arc<ReceiverState>>, request: Request) -> Response {
    let id = crate::logging::incoming_request_id(request.headers());
    let span = crate::logging::request_span(&id);
    async move {
        let Ok(permit) = Arc::clone(&state.capacity).try_acquire_owned() else {
            return refuse(
                &state,
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                true,
                &id,
                "unknown",
            );
        };
        receive_with_timeout(&state, &id, receive(&state, request, &id, permit)).await
    }
    .instrument(span)
    .await
}

async fn receive_with_timeout(
    state: &ReceiverState,
    id: &str,
    receive: impl std::future::Future<Output = Response>,
) -> Response {
    match tokio::time::timeout(REQUEST_TIMEOUT, receive).await {
        Ok(response) => response,
        // The stalled future is opaque on timeout: the message type may never
        // have been established, so `unknown` is the honest scalar.
        Err(_) => refuse(
            state,
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_timeout",
            true,
            id,
            "unknown",
        ),
    }
}

/// One verified `stream.online`: with no delivery dependencies this is the
/// historical ack-only behavior; with them, run the durable claim → send →
/// settle flow and answer its disposition — 200 acknowledges (posted,
/// duplicate, or not ours), a retryable 503 asks Twitch to redeliver after
/// a transient ledger/send failure. The claim fences make that redelivery
/// safe: it can never double-post (see `deliver_go_live`). Delivery runs in
/// a spawned task so the 20 s request timeout cannot cancel it after
/// `mark_started` commits but before the send settles; the task keeps
/// running to settle even if the request times out, and the Twitch retry is
/// then answered as a duplicate instead of losing the announcement.
async fn handle_notification(
    state: &Arc<ReceiverState>,
    stream: &two_bot_core::stream_funnel::StreamOnline,
    id: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let Some(deps) = &state.delivery else {
        tracing::info!(
            event = "eventsub_receiver",
            status = 200,
            "notification acknowledged"
        );
        return ack(id);
    };
    let task_deps = Arc::clone(deps);
    let task_stream = (*stream).clone();
    let (complete_tx, complete_rx) = oneshot::channel();
    {
        let mut children = state.children.lock().await;
        if state.admission_closed() {
            return refuse(
                state,
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                true,
                id,
                bounded_message_type("notification"),
            );
        }
        // Reap finished joins; each child reports its own failure.
        while children.try_join_next().is_some() {}
        let child_span = tracing::Span::current();
        // Armed before the block so a child dropped before its first poll
        // still reports its cancellation.
        let failure = ChildFailureReport { armed: true };
        children.spawn(
            async move {
                let mut failure = failure;
                let _permit = permit;
                let delivery = deliver_go_live(
                    task_deps.ledger.as_ref(),
                    task_deps.sender.as_ref(),
                    &task_deps.config,
                    &task_stream,
                )
                .await;
                let metrics = two_bot_core::metrics::global();
                let (attempted, succeeded, failed) = post_metric_counts(&delivery.outcome);
                if attempted {
                    metrics.eventsub_post("attempted");
                }
                if succeeded {
                    metrics.eventsub_post("succeeded");
                }
                if failed {
                    metrics.eventsub_post("failed");
                }
                let _ = complete_tx.send(delivery);
                failure.armed = false;
            }
            .instrument(child_span),
        );
    }
    let delivery = match complete_rx.await {
        Ok(delivery) => delivery,
        Err(_) => {
            return refuse(
                state,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                true,
                id,
                bounded_message_type("notification"),
            );
        }
    };
    if delivery.disposition.status == 200 {
        tracing::info!(
            event = "eventsub_receiver",
            status = 200,
            "notification acknowledged"
        );
        ack(id)
    } else {
        refuse(
            state,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            true,
            id,
            bounded_message_type("notification"),
        )
    }
}

fn record_verification_failure(metrics: &two_bot_core::metrics::Metrics, error: &EventSubError) {
    if *error == EventSubError::BadSignature {
        metrics.eventsub_classified("tampered");
    } else {
        metrics.eventsub_classified("ignored");
    }
}

async fn receive(
    state: &Arc<ReceiverState>,
    request: Request,
    id: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    // Exact path, no query: the Worker forwards only the sanitized shape, but
    // a direct `containerFetch` must not reach verification with extras.
    let path = request.uri().path();
    if path != EVENTSUB_PATH {
        return refuse(
            state,
            StatusCode::NOT_FOUND,
            "not_found",
            false,
            id,
            "unknown",
        );
    }
    if request.uri().query().is_some() {
        return refuse(
            state,
            StatusCode::BAD_REQUEST,
            "malformed",
            false,
            id,
            "unknown",
        );
    }
    if request.method() != Method::POST {
        let mut response = refuse(
            state,
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            false,
            id,
            "unknown",
        );
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    // Content type, case-insensitive, exactly the two spellings the Worker
    // allowlists. Anything else (including an encoding) is 415.
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_lowercase);
    if !matches!(
        media.as_deref(),
        Some("application/json") | Some("application/json; charset=utf-8")
    ) {
        return refuse(
            state,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            false,
            id,
            "unknown",
        );
    }

    let (parts, body) = request.into_parts();
    let headers = match DeliveryHeaders::from_lookup(|name| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    }) {
        Ok(headers) => headers,
        Err(_) => {
            // Headers missing or malformed: the message type is untrusted.
            return refuse(
                state,
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                false,
                id,
                "unknown",
            );
        }
    };
    let message_type = headers.message_type().to_owned();

    // No-restart rotation, when armed: the fenced DO attached the Worker's
    // current secret with its own HMAC. Swap before verifying this delivery;
    // any refresh failure refuses retryably without touching the stale
    // snapshot or the Twitch verification below.
    if let Some(reload) = state.reload.as_ref() {
        let refreshed = refresh_before_verify(
            reload,
            &state.secret,
            |name| {
                parts
                    .headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
            },
            id,
            now_ms_u64(),
        );
        if refreshed.is_err() {
            return refuse(
                state,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                true,
                id,
                bounded_message_type(&message_type),
            );
        }
    }

    let raw = match tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY_BYTES)).await {
        Ok(Ok(raw)) => raw,
        Ok(Err(_)) => {
            return refuse(
                state,
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                false,
                id,
                bounded_message_type(&message_type),
            );
        }
        Err(_) => {
            return refuse(
                state,
                StatusCode::REQUEST_TIMEOUT,
                "request_timeout",
                true,
                id,
                bounded_message_type(&message_type),
            );
        }
    };
    if raw.is_empty() {
        return refuse(
            state,
            StatusCode::BAD_REQUEST,
            "malformed",
            false,
            id,
            bounded_message_type(&message_type),
        );
    }

    two_bot_core::metrics::global().eventsub_received();
    let secret = state
        .secret
        .read()
        .expect("EventSub secret lock poisoned")
        .clone();
    if let Err(error) = verify_delivery(&secret, &headers, &raw, now_ms_i64()) {
        // Timestamp failures happen only after a valid HMAC. Only a signature
        // mismatch is evidence of a tampered delivery. `BodyTooLarge` cannot
        // arrive here (`to_bytes` caps first), but map it explicitly rather
        // than collapsing every variant into one arm.
        record_verification_failure(two_bot_core::metrics::global(), &error);
        if error == EventSubError::BodyTooLarge {
            return refuse(
                state,
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                false,
                id,
                bounded_message_type(&message_type),
            );
        }
        return refuse(
            state,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            false,
            id,
            bounded_message_type(&message_type),
        );
    }

    match classify(&message_type, &raw) {
        Ok(Delivery::Challenge(challenge)) => {
            two_bot_core::metrics::global().eventsub_classified("challenge");
            tracing::info!(
                event = "eventsub_receiver",
                status = 200,
                "challenge answered"
            );
            let mut response = Response::new(axum::body::Body::from(challenge));
            *response.status_mut() = StatusCode::OK;
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(Delivery::Notification(stream)) => {
            two_bot_core::metrics::global().eventsub_classified("notification");
            handle_notification(state, &stream, id, permit).await
        }
        Ok(Delivery::Revocation { reason, .. }) => {
            two_bot_core::metrics::global().eventsub_classified("revocation");
            // The bounded reconcile pass re-subscribes; here only acknowledge
            // so Twitch does not retry. The bounded `reason` scalar (never the
            // subscription id) answers revocation counts by reason from logs alone.
            tracing::info!(
                event = "eventsub_receiver",
                status = 200,
                reason = reason.as_str(),
                "revocation acknowledged"
            );
            ack(id)
        }
        Ok(Delivery::Ignored) => {
            two_bot_core::metrics::global().eventsub_classified("ignored");
            tracing::info!(
                event = "eventsub_receiver",
                status = 200,
                "delivery ignored"
            );
            ack(id)
        }
        // Deterministic planning errors: acknowledge with 2xx so Twitch does
        // not retry what will never succeed. A refused duplicate-key body is
        // permanent too: the retry carries the same bytes. Unknown/future
        // classification errors remain retryable through the fallback below.
        // Every error arm records its variant and shares the sampled warn budget.
        Err(e @ (EventSubError::WrongSubscription | EventSubError::InvalidBody))
        | Err(e @ EventSubError::DuplicateKeys) => {
            let variant = eventsub_error_label(&e);
            two_bot_core::metrics::global().eventsub_classified(variant);
            sampled_classify_warn(
                StatusCode::OK,
                "acknowledged",
                variant,
                bounded_message_type(&message_type),
            );
            ack(id)
        }
        Err(e @ EventSubError::InvalidChallenge) => {
            let variant = eventsub_error_label(&e);
            two_bot_core::metrics::global().eventsub_classified(variant);
            // Same `malformed` error class as a bad notification body, but
            // `message_type = "webhook_callback_verification"` separates
            // failed challenges in logs alone.
            sampled_classify_warn(
                StatusCode::BAD_REQUEST,
                "malformed",
                variant,
                bounded_message_type(&message_type),
            );
            envelope(StatusCode::BAD_REQUEST, "malformed", false, id)
        }
        Err(e) => {
            let variant = eventsub_error_label(&e);
            two_bot_core::metrics::global().eventsub_classified(variant);
            // A future classify error may be transient. Keep it retryable
            // rather than acknowledging it as a permanent delivery outcome.
            sampled_classify_warn(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                variant,
                bounded_message_type(&message_type),
            );
            envelope(StatusCode::SERVICE_UNAVAILABLE, "unavailable", true, id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    use std::sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Mutex, OnceLock,
    };
    use tower::ServiceExt as _;

    /// Protected delivery-capacity/shutdown acceptance (separate file; the
    /// Builder must not edit it). A descendant of this module, so it reuses
    /// the signing/request helpers and serializes on `RECEIVER_LOG_SERIAL`.
    mod delivery_shutdown_tests;

    impl ReceiverState {
        fn reload_secret(&self, config: &EventsubReceiverConfig) {
            *self.secret.write().expect("EventSub secret lock poisoned") = config.secret().clone();
        }
    }

    static NEXT_TEST_SECRET: AtomicU64 = AtomicU64::new(1);

    /// Receiver tests emit through the shared `refuse`/challenge callsites.
    /// `tracing-core` resolves a callsite's first registration against the
    /// registering thread's default, so a scoped capture can miss events if a
    /// sibling test registers those callsites first; the log-hygiene test
    /// therefore reads the process-wide `crate::tracing_capture::global()`.
    /// That capture is shared with every test in this binary, so each reader
    /// keeps only the text appended after its own start offset — and every
    /// router-driving test in this module serializes here, so a sibling's
    /// `eventsub delivery refused` / `challenge answered` lines cannot land in
    /// (or satisfy) another test's slice. Acquire it first, before anything
    /// that can emit through those callsites.
    static RECEIVER_LOG_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Runtime-generated signing secret: no literal key material reaches the
    /// HMAC, so CodeQL's hard-coded-key rule stays silent. Shared across tests
    /// in the binary via `OnceLock` so `config()` and `sign()` agree.
    fn test_secret() -> &'static str {
        static SECRET: OnceLock<String> = OnceLock::new();
        SECRET.get_or_init(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time is after the Unix epoch")
                .as_nanos();
            let nonce = NEXT_TEST_SECRET.fetch_add(1, Ordering::Relaxed);
            format!("{nanos:032x}{nonce:016x}")
        })
    }

    fn config() -> EventsubReceiverConfig {
        let mut vars = std::collections::HashMap::new();
        vars.insert("TWO_EVENTSUB".to_owned(), "1".to_owned());
        vars.insert("TWO_EVENTSUB_BIND".to_owned(), "127.0.0.1:8092".to_owned());
        vars.insert(
            "TWO_TWITCH_WEBHOOK_SECRET".to_owned(),
            test_secret().to_owned(),
        );
        EventsubReceiverConfig::from_map(&vars)
            .unwrap()
            .expect("enabled")
    }

    fn app() -> Router {
        router(Arc::new(ReceiverState::new(&config())))
    }

    fn sign(message_id: &str, timestamp: &str, body: &[u8]) -> String {
        let mut mac = <Hmac<Sha256>>::new_from_slice(test_secret().as_bytes()).unwrap();
        mac.update(message_id.as_bytes());
        mac.update(timestamp.as_bytes());
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn fresh_timestamp() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        two_bot_core::format_iso_millis(now)
    }

    #[derive(Clone)]
    struct EventSubLogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for EventSubLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_eventsub_logs() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
        // Share the global capture subscriber first so callsite interest stays
        // stable when peer tests hit the same log site on other threads;
        // the local JSON writer still captures only this test's events.
        let _global = crate::tracing_capture::global();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&bytes);
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || EventSubLogWriter(Arc::clone(&output)))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (bytes, guard)
    }

    struct TestHeaders<'a> {
        message_id: Option<&'a str>,
        timestamp: Option<&'a str>,
        signature: Option<&'a str>,
        message_type: Option<&'a str>,
    }

    fn request(
        method: &str,
        uri: &str,
        message_id: Option<&str>,
        timestamp: Option<&str>,
        signature: Option<&str>,
        message_type: Option<&str>,
        body: &'static str,
    ) -> Request<Body> {
        request_with_content_type(
            uri,
            "application/json",
            method,
            TestHeaders {
                message_id,
                timestamp,
                signature,
                message_type,
            },
            Body::from(body),
        )
    }

    fn request_with_content_type(
        uri: &str,
        content_type: &str,
        method: &str,
        headers: TestHeaders<'_>,
        body: Body,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        builder = builder.header("content-type", content_type);
        if let Some(value) = headers.message_id {
            builder = builder.header("twitch-eventsub-message-id", value);
        }
        if let Some(value) = headers.timestamp {
            builder = builder.header("twitch-eventsub-message-timestamp", value);
        }
        if let Some(value) = headers.signature {
            builder = builder.header("twitch-eventsub-message-signature", value);
        }
        if let Some(value) = headers.message_type {
            builder = builder.header("twitch-eventsub-message-type", value);
        }
        builder.body(body).unwrap()
    }

    fn challenge_body() -> &'static str {
        r#"{"challenge":"synthetic-challenge-0001","subscription":{"id":"synthetic-sub-0001","status":"webhook_callback_verification_pending","type":"stream.online","version":"1","condition":{"broadcaster_user_id":"123456"},"transport":{"method":"webhook","callback":"https://example.com/hooks/twitch"},"created_at":"2026-10-13T00:00:00Z"}}"#
    }

    #[tokio::test]
    async fn challenge_echoes_as_text_plain() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let signature = sign("synthetic-delivery-0001", &timestamp, body.as_bytes());
        let response = app()
            .oneshot(request(
                "POST",
                EVENTSUB_PATH,
                Some("synthetic-delivery-0001"),
                Some(&timestamp),
                Some(&signature),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/plain"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"synthetic-challenge-0001");
    }

    #[tokio::test]
    async fn bad_signature_is_401_without_echo() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let response = app()
            .oneshot(request(
                "POST",
                EVENTSUB_PATH,
                Some("synthetic-delivery-0001"),
                Some(&timestamp),
                Some("sha256=0000000000000000000000000000000000000000000000000000000000000000"),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], false);
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-challenge-0001"));
    }

    #[tokio::test]
    async fn unknown_message_type_is_acknowledged() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let body = r#"{"subscription":{"id":"synthetic-sub-0001","status":"enabled","type":"stream.online","version":"1","condition":{"broadcaster_user_id":"123456"},"transport":{"method":"webhook","callback":"https://example.com/hooks/twitch"},"created_at":"2026-10-13T00:00:00Z"}}"#;
        let timestamp = fresh_timestamp();
        let signature = sign("synthetic-delivery-0002", &timestamp, body.as_bytes());
        let response = app()
            .oneshot(request(
                "POST",
                EVENTSUB_PATH,
                Some("synthetic-delivery-0002"),
                Some(&timestamp),
                Some(&signature),
                Some("fixture-unknown-type"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], true);
    }

    #[tokio::test]
    async fn wrong_path_and_method_are_rejected() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let signature = sign("synthetic-delivery-0003", &timestamp, body.as_bytes());
        let not_found = app()
            .oneshot(request(
                "POST",
                "/hooks/fixture",
                Some("synthetic-delivery-0003"),
                Some(&timestamp),
                Some(&signature),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
        let method = app()
            .oneshot(request(
                "GET",
                EVENTSUB_PATH,
                Some("synthetic-delivery-0003"),
                Some(&timestamp),
                Some(&signature),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(method.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn deterministic_classification_errors_are_acknowledged() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // Valid signature over a notification body whose subscription is not
        // stream.online v1: deterministic, must be 2xx, never a retry.
        let body = r#"{"subscription":{"id":"synthetic-sub-0009","status":"enabled","type":"stream.offline","version":"1","condition":{"broadcaster_user_id":"123456"},"transport":{"method":"webhook","callback":"https://example.com/hooks/twitch"},"created_at":"2026-10-13T00:00:00Z"},"event":{"broadcaster_user_id":"123456"}}"#;
        let timestamp = fresh_timestamp();
        let signature = sign("synthetic-delivery-0009", &timestamp, body.as_bytes());
        let response = app()
            .oneshot(request(
                "POST",
                EVENTSUB_PATH,
                Some("synthetic-delivery-0009"),
                Some(&timestamp),
                Some(&signature),
                Some("notification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // --- Injected go-live delivery (durable ledger glue) ---

    use std::collections::{HashMap, VecDeque};
    use two_bot_core::stream_live_store::{
        ClaimOutcome, LedgerFuture, LiveClaim, LiveDeliveryConfig, LiveLedger, LiveSendError,
        LiveSender, SendFuture,
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FakeRow {
        Started,
        Delivered,
    }

    /// Scripted in-memory ledger: first claim wins, a started/delivered row
    /// dedupes, release frees only a started row. SQL fences are pinned by
    /// the core store integration tests; here only the receiver's use of
    /// the trait outcomes matters.
    #[derive(Default)]
    struct FakeLedger {
        rows: Mutex<HashMap<String, FakeRow>>,
    }

    impl LiveLedger for FakeLedger {
        fn claim<'a>(&'a self, claim: &'a LiveClaim) -> LedgerFuture<'a, ClaimOutcome> {
            Box::pin(async move {
                let mut rows = self.rows.lock().unwrap();
                Ok(if rows.contains_key(&claim.dedup_key) {
                    ClaimOutcome::Duplicate
                } else {
                    rows.insert(claim.dedup_key.clone(), FakeRow::Started);
                    ClaimOutcome::Claimed(two_bot_core::Secret::new("fake-token".to_owned()))
                })
            })
        }

        fn mark_started<'a>(
            &'a self,
            _dedup_key: &'a str,
            _claim_token: &'a str,
        ) -> LedgerFuture<'a, bool> {
            Box::pin(async move { Ok(true) })
        }

        fn mark_delivered<'a>(
            &'a self,
            dedup_key: &'a str,
            _claim_token: &'a str,
            _message_id: &'a str,
        ) -> LedgerFuture<'a, bool> {
            Box::pin(async move {
                self.rows
                    .lock()
                    .unwrap()
                    .insert(dedup_key.to_owned(), FakeRow::Delivered);
                Ok(true)
            })
        }

        fn release_started<'a>(
            &'a self,
            dedup_key: &'a str,
            _claim_token: &'a str,
        ) -> LedgerFuture<'a, bool> {
            Box::pin(async move {
                let mut rows = self.rows.lock().unwrap();
                Ok(rows.remove(dedup_key) == Some(FakeRow::Started))
            })
        }
    }

    #[derive(Default)]
    struct FakeSender {
        calls: Mutex<Vec<String>>,
        script: Mutex<VecDeque<Result<String, LiveSendError>>>,
    }

    impl FakeSender {
        fn scripted(answers: Vec<Result<String, LiveSendError>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(answers.into()),
            })
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LiveSender for FakeSender {
        fn send_live<'a>(&'a self, _channel_id: &'a str, content: &'a str) -> SendFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(content.to_owned());
                self.script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("script must answer every send")
            })
        }
    }

    fn notification_body() -> &'static str {
        r#"{"subscription":{"id":"synthetic-sub-0020","status":"enabled","type":"stream.online","version":"1","condition":{"broadcaster_user_id":"123456"},"transport":{"method":"webhook","callback":"https://example.com/hooks/twitch"},"created_at":"2026-10-13T00:00:00Z"},"event":{"id":"synthetic-stream-0020","broadcaster_user_id":"123456","broadcaster_user_login":"ourgamenight","broadcaster_user_name":"OurGameNight","type":"live","started_at":"2026-10-13T20:00:00Z"}}"#
    }

    fn delivery_app(sender: Arc<FakeSender>, broadcasters: Vec<String>) -> Router {
        let deps = DeliveryDeps {
            ledger: Arc::new(FakeLedger::default()),
            sender,
            config: LiveDeliveryConfig {
                broadcasters,
                invite_url: "https://discord.gg/example".to_owned(),
                channel_id: "777".to_owned(),
            },
        };
        router(Arc::new(ReceiverState::with_delivery(
            &config(),
            Some(deps),
        )))
    }

    async fn post_notification(app: Router, message_id: &str) -> axum::response::Response {
        let body = notification_body();
        let timestamp = fresh_timestamp();
        let signature = sign(message_id, &timestamp, body.as_bytes());
        app.oneshot(request(
            "POST",
            EVENTSUB_PATH,
            Some(message_id),
            Some(&timestamp),
            Some(&signature),
            Some("notification"),
            body,
        ))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn notification_posts_once_and_dedupes_the_retry() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let sender = FakeSender::scripted(vec![Ok("msg-1".to_owned())]);
        let app = delivery_app(Arc::clone(&sender), vec!["123456".to_owned()]);
        let first = post_notification(app.clone(), "synthetic-delivery-0020").await;
        assert_eq!(first.status(), StatusCode::OK);
        let retry = post_notification(app, "synthetic-delivery-0021").await;
        assert_eq!(retry.status(), StatusCode::OK);
        let calls = sender.calls();
        assert_eq!(calls.len(), 1, "the Twitch retry must not double-post");
        assert!(calls[0].contains("https://www.twitch.tv/ourgamenight"));
    }

    #[tokio::test]
    async fn notification_proven_no_send_is_retryable_then_posts() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let sender = FakeSender::scripted(vec![
            Err(LiveSendError::ProvenNoSend),
            Ok("msg-2".to_owned()),
        ]);
        let app = delivery_app(Arc::clone(&sender), vec!["123456".to_owned()]);
        let first = post_notification(app.clone(), "synthetic-delivery-0022").await;
        assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["retryable"], true);
        let retry = post_notification(app, "synthetic-delivery-0023").await;
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(sender.calls().len(), 2);
    }

    #[tokio::test]
    async fn notification_for_unlisted_broadcaster_never_sends() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let sender = FakeSender::scripted(vec![]);
        let app = delivery_app(Arc::clone(&sender), vec!["999".to_owned()]);
        let response = post_notification(app, "synthetic-delivery-0024").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(sender.calls().is_empty());
    }

    // --- Shutdown-path regressions (review pins; builder-owned) ---

    /// Send gate for shutdown-path regressions: every send blocks on
    /// `release` before answering, so a test can hold a real delivery child
    /// mid-send, drop or drain its owner, then release and assert settlement.
    struct BlockingSender {
        entered: AtomicUsize,
        release: Semaphore,
        calls: Mutex<Vec<String>>,
    }

    impl BlockingSender {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: AtomicUsize::new(0),
                release: Semaphore::new(0),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LiveSender for BlockingSender {
        fn send_live<'a>(&'a self, _channel_id: &'a str, content: &'a str) -> SendFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(content.to_owned());
                self.entered.fetch_add(1, Ordering::SeqCst);
                self.release
                    .acquire()
                    .await
                    .expect("release gate stays open")
                    .forget();
                Ok("gated-msg-1".to_owned())
            })
        }
    }

    fn delivery_deps_for(ledger: Arc<FakeLedger>, sender: Arc<dyn LiveSender>) -> DeliveryDeps {
        DeliveryDeps {
            ledger,
            sender,
            config: LiveDeliveryConfig {
                broadcasters: vec!["123456".to_owned()],
                invite_url: "https://discord.gg/example".to_owned(),
                channel_id: "777".to_owned(),
            },
        }
    }

    /// One `two_bot_eventsub_posts_total` counter from the process-global
    /// registry. Callers hold `RECEIVER_LOG_SERIAL` so the delta cannot race
    /// a sibling emission.
    fn post_count(outcome: &str) -> u64 {
        let exposition = two_bot_core::metrics::global().render(None);
        let prefix = format!("two_bot_eventsub_posts_total{{outcome=\"{outcome}\"}} ");
        exposition
            .lines()
            .find_map(|line| line.strip_prefix(&prefix)?.parse::<u64>().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn draining_receiver_refuses_notification_without_starting_delivery() {
        // The shutdown admission guard: after `close_admission`, an
        // already-accepted request (e.g. a slow body that finished verifying
        // after the latch) must refuse with retryable 503 `busy` instead of
        // spawning a delivery child during the drain.
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let ledger = Arc::new(FakeLedger::default());
        let sender = FakeSender::scripted(vec![Ok("msg-guard-1".to_owned())]);
        let state = Arc::new(ReceiverState::with_delivery(
            &config(),
            Some(delivery_deps_for(Arc::clone(&ledger), sender.clone())),
        ));
        BoundEventsubReceiver::close_admission(&state).await;
        let response =
            post_notification(router(Arc::clone(&state)), "synthetic-drain-guard-1").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "busy");
        assert_eq!(value["error"]["retryable"], true);
        assert!(
            ledger.rows.lock().unwrap().is_empty(),
            "a refused notification must not claim"
        );
        assert!(
            sender.calls().is_empty(),
            "a refused notification must not send"
        );
        assert_eq!(
            state.children.lock().await.len(),
            0,
            "a refused notification must not spawn a delivery child"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_exhaustion_detaches_child_so_it_still_settles_once() {
        // The `join_children` deadline branch must detach, not abort: after
        // `serve` reports exhaustion, releasing the send still settles the
        // same child once and answers its request with one terminal metric.
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let attempted_before = post_count("attempted");
        let succeeded_before = post_count("succeeded");
        let failed_before = post_count("failed");
        let ledger = Arc::new(FakeLedger::default());
        let sender = BlockingSender::new();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral bind must succeed");
        let state = Arc::new(ReceiverState::with_delivery(
            &config(),
            Some(delivery_deps_for(Arc::clone(&ledger), sender.clone())),
        ));
        let bound = BoundEventsubReceiver {
            listener,
            state: Arc::clone(&state),
        };
        let in_flight = tokio::spawn(post_notification(
            router(Arc::clone(&state)),
            "synthetic-detach-1",
        ));
        for _ in 0..10_000 {
            if sender.entered.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sender.entered.load(Ordering::SeqCst),
            1,
            "the delivery must block in its send before shutdown latches"
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        shutdown_tx.send_replace(true);
        let error = bound
            .serve(shutdown_rx)
            .await
            .expect_err("deadline exhaustion must be reported, not success");
        assert_eq!(
            error.to_string(),
            "EventSub receiver shutdown deadline exceeded"
        );
        assert_eq!(
            state.children.lock().await.len(),
            0,
            "the unfinished child leaves the receiver's join set detached"
        );

        sender.release.add_permits(1);
        let response = in_flight.await.expect("request task");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the detached child must settle and answer, not be cancelled"
        );
        assert!(ledger
            .rows
            .lock()
            .unwrap()
            .values()
            .all(|row| *row == FakeRow::Delivered));
        assert_eq!(sender.calls().len(), 1, "exactly one send attempt");
        assert_eq!(post_count("attempted"), attempted_before + 1);
        assert_eq!(post_count("succeeded"), succeeded_before + 1);
        assert_eq!(post_count("failed"), failed_before);
    }

    #[tokio::test]
    async fn query_string_is_refused_before_verification() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // Signed exactly like the happy path: the query gate runs first, so a
        // valid signature must still answer 400, never reach the receiver.
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let signature = sign("synthetic-delivery-0011", &timestamp, body.as_bytes());
        let response = app()
            .oneshot(request(
                "POST",
                "/hooks/twitch?x=1",
                Some("synthetic-delivery-0011"),
                Some(&timestamp),
                Some(&signature),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "malformed");
        assert_eq!(value["error"]["retryable"], false);
    }

    #[tokio::test]
    async fn wrong_content_type_is_refused() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let message_id = "synthetic-delivery-0012";
        let signature = sign(message_id, &timestamp, body.as_bytes());
        for content_type in ["text/plain", "application/json; charset=iso-8859-1"] {
            let response = app()
                .oneshot(request_with_content_type(
                    EVENTSUB_PATH,
                    content_type,
                    "POST",
                    TestHeaders {
                        message_id: Some(message_id),
                        timestamp: Some(&timestamp),
                        signature: Some(&signature),
                        message_type: Some("webhook_callback_verification"),
                    },
                    Body::from(body),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type}"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"]["code"], "unsupported_media_type");
            assert_eq!(value["error"]["retryable"], false);
        }
        // The allowlisted utf-8 spelling passes the gate: same signed bytes
        // answer the challenge instead of refusing.
        let allowed = app()
            .oneshot(request_with_content_type(
                EVENTSUB_PATH,
                "application/json; charset=utf-8",
                "POST",
                TestHeaders {
                    message_id: Some(message_id),
                    timestamp: Some(&timestamp),
                    signature: Some(&signature),
                    message_type: Some("webhook_callback_verification"),
                },
                Body::from(body),
            ))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn oversize_body_is_refused() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // Headers pass `from_lookup`; the 64 KiB cap triggers before verify.
        let timestamp = fresh_timestamp();
        let big = vec![b'a'; MAX_BODY_BYTES + 1];
        let signature = sign("synthetic-delivery-0013", &timestamp, &big);
        let response = app()
            .oneshot(request_with_content_type(
                EVENTSUB_PATH,
                "application/json",
                "POST",
                TestHeaders {
                    message_id: Some("synthetic-delivery-0013"),
                    timestamp: Some(&timestamp),
                    signature: Some(&signature),
                    message_type: Some("notification"),
                },
                Body::from(big),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "payload_too_large");
        assert_eq!(value["error"]["retryable"], false);
    }

    #[tokio::test]
    async fn malformed_challenge_is_refused() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // Empty and non-graphic challenges are `InvalidChallenge`: 400, never
        // an ack. Each body is signed exactly as sent.
        let (logs, _subscriber) = capture_eventsub_logs();
        for challenge in ["", "has space"] {
            // Pin each malformed payload's log fields at the start of a
            // sampling window; the receiver-test lock excludes peer requests.
            REFUSAL_WARN_SAMPLE.store(0, Ordering::Relaxed);
            let body = format!(
                r#"{{"challenge":{challenge:?},"subscription":{{"id":"synthetic-sub-0014","status":"webhook_callback_verification_pending","type":"stream.online","version":"1","condition":{{"broadcaster_user_id":"123456"}},"transport":{{"method":"webhook","callback":"https://example.com/hooks/twitch"}},"created_at":"2026-10-13T00:00:00Z"}}}}"#
            );
            let timestamp = fresh_timestamp();
            let signature = sign("synthetic-delivery-0014", &timestamp, body.as_bytes());
            let response = app()
                .oneshot(request_with_content_type(
                    EVENTSUB_PATH,
                    "application/json",
                    "POST",
                    TestHeaders {
                        message_id: Some("synthetic-delivery-0014"),
                        timestamp: Some(&timestamp),
                        signature: Some(&signature),
                        message_type: Some("webhook_callback_verification"),
                    },
                    Body::from(body),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{challenge:?}");
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"]["code"], "malformed");
            assert_eq!(value["error"]["retryable"], false);
        }

        let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("\"event\":\"eventsub_receiver\"").count(), 2);
        assert_eq!(
            logs.matches("\"message_type\":\"webhook_callback_verification\"")
                .count(),
            2
        );
        assert_eq!(logs.matches("\"error_class\":\"malformed\"").count(), 2);
        assert!(!logs.contains("has space"));
        assert!(!logs.contains("synthetic-delivery-0014"));
        assert!(!logs.contains("https://example.com/hooks/twitch"));
    }

    #[tokio::test]
    async fn busy_returns_503_with_retryable() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // Hold every permit: the semaphore gate runs before path, method,
        // content-type and verification, so even a bare request gets 503.
        let state = Arc::new(ReceiverState::new(&config()));
        let _permits = (0..MAX_REQUESTS)
            .map(|_| state.capacity.clone().try_acquire_owned().expect("permit"))
            .collect::<Vec<_>>();
        let response = router(Arc::clone(&state))
            .oneshot(request("POST", EVENTSUB_PATH, None, None, None, None, ""))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "busy");
        assert_eq!(value["error"]["retryable"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_body_times_out_with_408_and_retryable() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        // A body that never ends must hit the 5 s read budget instead of
        // holding one of the 32 permits: 408 `request_timeout`, retriable.
        let timestamp = fresh_timestamp();
        let pending = Body::from_stream(futures_util::stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >());
        let stalled = request_with_content_type(
            EVENTSUB_PATH,
            "application/json",
            "POST",
            TestHeaders {
                message_id: Some("synthetic-delivery-0015"),
                timestamp: Some(&timestamp),
                signature: Some(
                    "sha256=0000000000000000000000000000000000000000000000000000000000000000",
                ),
                message_type: Some("notification"),
            },
            pending,
        );
        let mut pending_response = Box::pin(app().oneshot(stalled));
        assert!(
            futures_util::future::poll_immediate(&mut pending_response)
                .await
                .is_none(),
            "receiver must wait for the slow body"
        );
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(
            futures_util::future::poll_immediate(&mut pending_response)
                .await
                .is_none(),
            "receiver must still wait before the 5 s body budget"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        let response = futures_util::future::poll_immediate(pending_response)
            .await
            .expect("slow body must time out within 6 s")
            .unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "request_timeout");
        assert_eq!(value["error"]["retryable"], true);
    }

    // Webhook-secret reload coverage: the no-restart rotation contract.
    //
    // Tests rotate one bound ReceiverState through its test-visible reload
    // seam, then verify deliveries through the same router. Production binds
    // the initial secret at startup; runtime configuration wiring remains a
    // separate follow-up. Secrets are runtime-generated per test, so no key
    // material appears in source or overlaps the module's signing fixture.

    /// Runtime-generated reload secret: never a literal, so the hardcoded-key
    /// rule stays silent. The embedded counter makes every call distinct,
    /// even within the same nanosecond.
    fn fresh_reload_secret() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time is after the Unix epoch")
            .as_nanos();
        let nonce = NEXT_TEST_SECRET.fetch_add(1, Ordering::Relaxed);
        format!("reload-{nanos:032x}-{nonce:016x}")
    }

    /// Build a parsed test config carrying `secret`; this does not mutate a
    /// bound receiver. Runtime config reload wiring is covered separately.
    fn reload_config_for(secret: &str) -> EventsubReceiverConfig {
        let mut vars = std::collections::HashMap::new();
        vars.insert("TWO_EVENTSUB".to_owned(), "1".to_owned());
        vars.insert("TWO_EVENTSUB_BIND".to_owned(), "127.0.0.1:8092".to_owned());
        vars.insert("TWO_TWITCH_WEBHOOK_SECRET".to_owned(), secret.to_owned());
        EventsubReceiverConfig::from_map(&vars)
            .unwrap()
            .expect("enabled")
    }

    fn sign_with(secret: &str, message_id: &str, timestamp: &str, body: &[u8]) -> String {
        let mut mac = <Hmac<Sha256>>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(message_id.as_bytes());
        mac.update(timestamp.as_bytes());
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    async fn reload_response(
        router: Router,
        message_id: &str,
        timestamp: &str,
        signature: &str,
        body: &'static str,
    ) -> axum::response::Response {
        router
            .oneshot(request(
                "POST",
                EVENTSUB_PATH,
                Some(message_id),
                Some(timestamp),
                Some(signature),
                Some("webhook_callback_verification"),
                body,
            ))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn reloaded_secret_verifies_new_deliveries() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let old_secret = fresh_reload_secret();
        let new_secret = fresh_reload_secret();
        assert_ne!(old_secret, new_secret, "rotation must change the secret");
        let state = Arc::new(ReceiverState::new(&reload_config_for(&old_secret)));
        let bound = router(Arc::clone(&state));
        state.reload_secret(&reload_config_for(&new_secret));

        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let message_id = "synthetic-reload-0001";
        let signature = sign_with(&new_secret, message_id, &timestamp, body.as_bytes());
        let response = reload_response(bound, message_id, &timestamp, &signature, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/plain"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"synthetic-challenge-0001");
    }

    #[tokio::test]
    async fn pre_reload_secret_is_rejected_after_reload() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let old_secret = fresh_reload_secret();
        let new_secret = fresh_reload_secret();
        let state = Arc::new(ReceiverState::new(&reload_config_for(&old_secret)));
        let bound = router(Arc::clone(&state));
        let body = challenge_body();
        let timestamp = fresh_timestamp();

        let before_id = "synthetic-reload-0002";
        let before_signature = sign_with(&old_secret, before_id, &timestamp, body.as_bytes());
        let before = reload_response(
            bound.clone(),
            before_id,
            &timestamp,
            &before_signature,
            body,
        )
        .await;
        assert_eq!(before.status(), StatusCode::OK);

        state.reload_secret(&reload_config_for(&new_secret));
        let old_id = "synthetic-reload-0003";
        let old_signature = sign_with(&old_secret, old_id, &timestamp, body.as_bytes());
        let stale = reload_response(bound.clone(), old_id, &timestamp, &old_signature, body).await;
        assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(
            stale.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a stale secret is a deterministic refusal, never a 500"
        );
        let bytes = axum::body::to_bytes(stale.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "unauthorized");
        assert_eq!(value["error"]["retryable"], false);
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-challenge-0001"));

        let new_id = "synthetic-reload-0004";
        let new_signature = sign_with(&new_secret, new_id, &timestamp, body.as_bytes());
        let fresh = reload_response(bound, new_id, &timestamp, &new_signature, body).await;
        assert_eq!(fresh.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn reload_path_never_logs_or_debugs_secret_material() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let old_secret = fresh_reload_secret();
        let new_secret = fresh_reload_secret();
        let secrets = [&old_secret, &new_secret];
        // `Debug` on either side of the rotation redacts both secrets.
        for config in [
            reload_config_for(&old_secret),
            reload_config_for(&new_secret),
        ] {
            for rendered in [format!("{config:?}"), format!("{config:#?}")] {
                for secret in secrets {
                    assert!(
                        !rendered.contains(secret.as_str()),
                        "reloaded config Debug leaked secret material"
                    );
                }
                assert!(rendered.contains("[REDACTED]"));
            }
            for rendered in [
                format!("{:?}", config.secret()),
                format!("{:#?}", config.secret()),
            ] {
                for secret in secrets {
                    assert!(
                        !rendered.contains(secret.as_str()),
                        "webhook secret Debug leaked secret material"
                    );
                }
                assert!(rendered.contains("[REDACTED]"));
            }
        }
        // Exercise the reload on one bound state, and read its subsequent
        // refusal and acknowledgement events from the process-wide capture
        // (see `RECEIVER_LOG_SERIAL`). Calling `global()` here ensures the
        // process-wide dispatch is installed before the start offset; that
        // one-time install (`Dispatch::new`) rebuilds every callsite's
        // cached interest against the live dispatches, so a sibling that
        // registered these callsites before the install cannot starve this
        // test of events.
        let capture = crate::tracing_capture::global();
        let start = capture.text().len();
        let state = Arc::new(ReceiverState::new(&reload_config_for(&old_secret)));
        let bound = router(Arc::clone(&state));
        let body = challenge_body();
        state.reload_secret(&reload_config_for(&new_secret));
        let timestamp = fresh_timestamp();
        let old_id = "synthetic-reload-0006";
        let old_signature = sign_with(&old_secret, old_id, &timestamp, body.as_bytes());
        // The receiver-test lock isolates this sampling window for the
        // refusal redaction assertions below; sampling still runs normally.
        REFUSAL_WARN_SAMPLE.store(0, Ordering::Relaxed);
        let refused =
            reload_response(bound.clone(), old_id, &timestamp, &old_signature, body).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let refused_bytes = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&refused_bytes).contains(&old_secret));
        assert!(!String::from_utf8_lossy(&refused_bytes).contains(&new_secret));

        let new_id = "synthetic-reload-0007";
        let new_signature = sign_with(&new_secret, new_id, &timestamp, body.as_bytes());
        let accepted = reload_response(bound, new_id, &timestamp, &new_signature, body).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted_bytes = axum::body::to_bytes(accepted.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&accepted_bytes[..], b"synthetic-challenge-0001");
        tracing::info!("reload log capture live");

        let text = capture.text().split_off(start);
        assert!(
            text.contains("reload log capture live"),
            "log capture missed events; the redaction assertions would pass vacuously"
        );
        assert!(text.contains("eventsub delivery refused"));
        assert!(text.contains("challenge answered"));
        for secret in secrets {
            assert!(
                !text.contains(secret.as_str()),
                "secret material reached the reload-path logs"
            );
        }
    }

    // --- Armed no-restart rotation: the HTTP-boundary contract ---
    //
    // Builder-owned integration coverage for the armed refresh gate in
    // `receive()`: the DO-attached refresh headers swap the snapshot before
    // Twitch verification, and any refresh failure refuses retryably without
    // verifying against the stale secret. Disabling the gate must turn these
    // red: the rotated-secret challenge would 401 against the stale snapshot,
    // and the missing-refresh delivery (valid under the current secret) would
    // answer 200. All key material is runtime-generated per test, as above;
    // request ids use the generated Crockford shape so the receiver honors
    // the id the refresh was signed against.

    /// Armed config: startup secret plus the Operator reload key.
    fn armed_config_for(secret: &str, reload_key: &str) -> EventsubReceiverConfig {
        let mut vars = std::collections::HashMap::new();
        vars.insert("TWO_EVENTSUB".to_owned(), "1".to_owned());
        vars.insert("TWO_EVENTSUB_BIND".to_owned(), "127.0.0.1:8092".to_owned());
        vars.insert("TWO_TWITCH_WEBHOOK_SECRET".to_owned(), secret.to_owned());
        vars.insert("TWO_EVENTSUB_RELOAD_KEY".to_owned(), reload_key.to_owned());
        EventsubReceiverConfig::from_map(&vars)
            .unwrap()
            .expect("enabled")
    }

    /// Generated-shape request id, so `incoming_request_id` honors the id
    /// the refresh headers were signed against.
    fn fresh_armed_request_id() -> String {
        let now_ms: u64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time is after the Unix epoch")
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        two_bot_core::internal_actions::new_request_id(now_ms, &rand::random())
    }

    fn fresh_refresh_nonce() -> String {
        hex::encode(rand::random::<[u8; 16]>())
    }

    fn refresh_timestamp_now() -> String {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time is after the Unix epoch")
            .as_secs()
            .to_string()
    }

    /// Validly signed refresh headers binding `candidate` to `request_id`
    /// under `reload_key`: the (secret, timestamp, nonce, signature) tuple
    /// the fenced DO would attach to the delivery.
    fn signed_refresh(
        reload_key: &str,
        candidate: &str,
        timestamp: &str,
        nonce: &str,
        request_id: &str,
    ) -> (String, String, String, String) {
        let signature = two_bot_core::eventsub_refresh::sign(
            reload_key.as_bytes(),
            timestamp,
            nonce,
            request_id,
            candidate.as_bytes(),
        );
        (
            candidate.to_owned(),
            timestamp.to_owned(),
            nonce.to_owned(),
            signature,
        )
    }

    /// Challenge delivery through the armed router: Twitch headers plus the
    /// DO-attached refresh headers. `twitch` is (message id, timestamp,
    /// signature); `refresh` is `None` for the missing-refresh case.
    fn armed_challenge_request(
        request_id: &str,
        refresh: Option<(String, String, String, String)>,
        twitch: (&str, &str, &str),
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(EVENTSUB_PATH)
            .header("content-type", "application/json")
            .header("x-request-id", request_id)
            .header("twitch-eventsub-message-id", twitch.0)
            .header("twitch-eventsub-message-timestamp", twitch.1)
            .header("twitch-eventsub-message-signature", twitch.2)
            .header(
                "twitch-eventsub-message-type",
                "webhook_callback_verification",
            );
        if let Some((secret, refresh_ts, nonce, refresh_sig)) = refresh {
            builder = builder
                .header("x-two-eventsub-secret", secret)
                .header("x-two-eventsub-timestamp", refresh_ts)
                .header("x-two-eventsub-nonce", nonce)
                .header("x-two-eventsub-signature", refresh_sig);
        }
        builder.body(Body::from(challenge_body())).unwrap()
    }

    #[tokio::test]
    async fn armed_refresh_swaps_before_twitch_verification() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let old_secret = fresh_reload_secret();
        let new_secret = fresh_reload_secret();
        let reload_key = fresh_reload_secret();
        assert_ne!(old_secret, new_secret, "rotation must change the secret");
        let state = Arc::new(ReceiverState::new(&armed_config_for(
            &old_secret,
            &reload_key,
        )));
        let bound = router(Arc::clone(&state));

        // The DO attached the current secret under this delivery's request
        // id; the receiver swaps before verifying, so a challenge signed
        // with the ROTATED secret answers 200 on the first armed request.
        // With the gate disabled this would 401 against the stale snapshot.
        let request_id = fresh_armed_request_id();
        let refresh_ts = refresh_timestamp_now();
        let nonce = fresh_refresh_nonce();
        let refresh = signed_refresh(&reload_key, &new_secret, &refresh_ts, &nonce, &request_id);
        let body = challenge_body();
        let timestamp = fresh_timestamp();
        let message_id = "synthetic-armed-0001";
        let twitch_sig = sign_with(&new_secret, message_id, &timestamp, body.as_bytes());
        let response = bound
            .oneshot(armed_challenge_request(
                &request_id,
                Some(refresh),
                (message_id, &timestamp, &twitch_sig),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/plain"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"synthetic-challenge-0001");
    }

    #[tokio::test]
    async fn armed_refresh_failure_refuses_retryable_without_verifying() {
        let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
        let old_secret = fresh_reload_secret();
        let reload_key = fresh_reload_secret();
        let state = Arc::new(ReceiverState::new(&armed_config_for(
            &old_secret,
            &reload_key,
        )));
        let bound = router(Arc::clone(&state));
        let body = challenge_body();

        // Missing refresh headers, but a Twitch signature valid under the
        // current secret: armed, the gate refuses before verification. With
        // the gate disabled this would answer the challenge.
        let request_id = fresh_armed_request_id();
        let timestamp = fresh_timestamp();
        let message_id = "synthetic-armed-0002";
        let twitch_sig = sign_with(&old_secret, message_id, &timestamp, body.as_bytes());
        let missing = bound
            .clone()
            .oneshot(armed_challenge_request(
                &request_id,
                None,
                (message_id, &timestamp, &twitch_sig),
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(missing.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "unavailable");
        assert_eq!(value["error"]["retryable"], true);

        // Forged refresh (signed under the wrong key) with an otherwise
        // valid delivery: the same retryable refusal, never 200 or 401.
        let forged_id = fresh_armed_request_id();
        let forged_ts = refresh_timestamp_now();
        let wrong_key = fresh_reload_secret();
        let wrong_candidate = fresh_reload_secret();
        let forged_nonce = fresh_refresh_nonce();
        let forged = signed_refresh(
            &wrong_key,
            &wrong_candidate,
            &forged_ts,
            &forged_nonce,
            &forged_id,
        );
        let forged_message_id = "synthetic-armed-0003";
        let forged_sig = sign_with(&old_secret, forged_message_id, &timestamp, body.as_bytes());
        let forged_response = bound
            .oneshot(armed_challenge_request(
                &forged_id,
                Some(forged),
                (forged_message_id, &timestamp, &forged_sig),
            ))
            .await
            .unwrap();
        assert_eq!(forged_response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(forged_response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "unavailable");
        assert_eq!(value["error"]["retryable"], true);
    }
}
