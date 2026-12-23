//! HTTP surface: liveness `/health`, readiness `/readyz`, identity `/version`.
//!
//! The Container supervisor polls these; the DO keepalive (wrangler/)
//! forwards them so an idle container still renews its activity timeout.
//! `/health` is always 200 when the process answers. `/readyz` is 200 only
//! when every component reports ready, else 503 with the per-component
//! breakdown — never a bare error string. `/version` is always 200 with the
//! stamped build identity, so a deploy records what it serves without
//! judging readiness.

use std::io::Read;
use std::sync::{atomic::AtomicBool, Arc, OnceLock};

use axum::{http::StatusCode, routing::get, Json, Router};
use tokio::{net::TcpListener, sync::RwLock};
use tower_http::trace::{MakeSpan, TraceLayer};
use tracing::{instrument::WithSubscriber, Instrument};
use twilight_model::gateway::Intents;
use two_bot::event_capture::CaptureHealth;
use two_bot_core::{ComponentStatus, HealthReport};

use crate::gateway::{GatewayState, ShardState};
use crate::gateway_failure::{FailureSlot, GatewayFailure};

const BUILD_REVISION: &str = match option_env!("BOT_BUILD_REVISION") {
    Some(revision) => revision,
    None => "unknown",
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployStamp {
    build_id: String,
    deploy_id: String,
}

fn deploy_stamp() -> (&'static str, &'static str) {
    let compiled_build = option_env!("BOT_BUILD_ID").unwrap_or("unknown");
    let compiled_deploy = option_env!("BOT_DEPLOY_ID").unwrap_or("unknown");
    if BUILD_REVISION == "unknown" || compiled_build != "unknown" || compiled_deploy != "unknown" {
        return (compiled_build, compiled_deploy);
    }
    static STAMP: OnceLock<Option<DeployStamp>> = OnceLock::new();
    let stamp = STAMP.get_or_init(|| {
        let file = std::fs::File::open("/etc/two-bot-build-identity.json").ok()?;
        read_deploy_stamp(file, BUILD_REVISION)
    });
    stamp
        .as_ref()
        .map_or((compiled_build, compiled_deploy), |stamp| {
            (stamp.build_id.as_str(), stamp.deploy_id.as_str())
        })
}

fn read_deploy_stamp(reader: impl Read, revision: &str) -> Option<DeployStamp> {
    let mut bytes = Vec::new();
    reader.take(257).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 256 {
        return None;
    }
    let stamp: DeployStamp = serde_json::from_slice(&bytes).ok()?;
    let (run, attempt) = stamp.build_id.split_once('-')?;
    let (_, sha7) = stamp.deploy_id.rsplit_once('+')?;
    ([run, attempt]
        .into_iter()
        .all(|id| !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit()))
        && Some(sha7) == revision.get(..7)
        && stamp.deploy_id.len() <= 32)
        .then_some(stamp)
}

/// Staging rollback-drill injection (the drill workflow was removed): when
/// active, readiness reports the gateway `down` through the real `/readyz`
/// computation so the deploy gate fails and auto-rolls back. It activates
/// only under both exact values below — the deployment-environment marker
/// the Worker carries only in its staging vars, and the injection switch
/// that reaches the container only from a generated staging deploy config.
/// Every other combination (unset, `production`, a typo, a truthy spelling
/// other than `1`) is off, so production refuses it by construction.
pub const DEPLOY_ENV_VAR: &str = "TWO_DEPLOY_ENV";
pub const GATEWAY_FAIL_INJECTION_VAR: &str = "TWO_GATEWAY_READINESS_FAIL_INJECTION";

/// Pure fence: staging marker exactly `staging` AND injection exactly `1`.
#[must_use]
pub fn gateway_failure_injection_active(deploy_env: Option<&str>, injection: Option<&str>) -> bool {
    deploy_env == Some("staging") && injection == Some("1")
}

/// The fence read once from the process environment at boot.
#[must_use]
pub fn gateway_failure_injection_from_env() -> bool {
    let deploy_env = std::env::var(DEPLOY_ENV_VAR).ok();
    let injection = std::env::var(GATEWAY_FAIL_INJECTION_VAR).ok();
    gateway_failure_injection_active(deploy_env.as_deref(), injection.as_deref())
}

/// Readiness reflects the live database, not only successful boot.
#[derive(Clone)]
pub struct SharedState {
    pub gateway: Arc<RwLock<GatewayState>>,
    pub database: Option<sqlx::PgPool>,
    /// Why the gateway task last stopped (TOG-13044); empty until it fails.
    pub failure: FailureSlot,
    /// Verifier for the private backfill progress route: the same
    /// `TWO_INTERNAL_KEYS` ring as the internal-action receiver. Empty by
    /// default (every read refuses); production attaches `from_env()`, tests
    /// attach an explicit spec. Lives in listener state — not an `Extension`
    /// layer — so the handler stays a `State + Request` pair like the
    /// receiver's `handle`.
    pub backfill_ring: crate::ops_backfill::SharedRing,
    event_permission_readback: Option<Arc<crate::event_permission_readback::Readback>>,
    music_callback: Option<Arc<crate::music_callback::Readback>>,
    /// Resolved staging-drill injection (see
    /// [`gateway_failure_injection_active`]); false unless production wiring
    /// attaches the fenced env read. The gateway itself keeps running —
    /// only readiness reports it down, which is what the deploy gate reads.
    pub gateway_fail_injected: bool,
    /// Transition latch for the `/ops` event-store snapshot probe: false
    /// while the last probe succeeded, true while it fails. The `/ops`
    /// handlers log `ops_snapshot_failed` on the ok→failed edge only, so a
    /// steady outage emits one line; recovery resets it silently and re-arms
    /// the next edge. Shared by `/ops/summary` and `/ops/backfill` through
    /// the cloned state, so the two endpoints never double-log one outage.
    pub ops_snapshot_failed: Arc<AtomicBool>,
    pub(crate) statbot_capture_writers: Arc<OnceLock<[CaptureHealth; 2]>>,
    pub(crate) privileged_intent_grants:
        Arc<std::sync::OnceLock<crate::preflight::PrivilegedIntentGrants>>,
    /// Held while a database login check runs, so at most one runs at a time.
    database_access_check: Arc<tokio::sync::Mutex<LastAccessCheck>>,
}

const PASSING_LOGIN_CHECK_REUSED_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Default)]
struct LastAccessCheck {
    /// Findings last logged, so `/readyz` polls log a line only when the
    /// result changes.
    logged: Option<Vec<String>>,
    passed: Option<(tokio::time::Instant, String)>,
}

impl SharedState {
    pub fn new(gateway: Arc<RwLock<GatewayState>>, database: Option<sqlx::PgPool>) -> Self {
        Self {
            gateway,
            database,
            failure: FailureSlot::default(),
            backfill_ring: crate::ops_backfill::SharedRing::empty(),
            event_permission_readback: None,
            music_callback: None,
            gateway_fail_injected: false,
            ops_snapshot_failed: Arc::new(AtomicBool::new(false)),
            statbot_capture_writers: Arc::default(),
            privileged_intent_grants: Arc::default(),
            database_access_check: Arc::default(),
        }
    }

    /// Attach the backfill verifier without disturbing the other fields.
    pub fn with_backfill_ring(mut self, ring: crate::ops_backfill::SharedRing) -> Self {
        self.backfill_ring = ring;
        self
    }

    pub(crate) fn with_event_permission_readback(
        mut self,
        readback: Option<crate::event_permission_readback::Readback>,
    ) -> Self {
        self.event_permission_readback = readback.map(Arc::new);
        self
    }

    pub(crate) fn music_callback(&self) -> Option<Arc<crate::music_callback::Readback>> {
        self.music_callback.clone()
    }

    pub(crate) fn with_music_callback(
        mut self,
        readback: Option<crate::music_callback::Readback>,
    ) -> Self {
        self.music_callback = readback.map(Arc::new);
        self
    }

    /// Attach the resolved drill-injection fence without disturbing the
    /// other fields. Callers pass [`gateway_failure_injection_from_env`],
    /// never a raw env value, so the staging marker cannot be skipped.
    pub fn with_gateway_fail_injection(mut self, active: bool) -> Self {
        self.gateway_fail_injected = active;
        self
    }
}

/// Build the router (split out for tests: no socket needed).
#[cfg(test)]
pub fn router(state: SharedState) -> Router {
    router_with_jobs(state, crate::jobs::statuses(&[], true))
}

pub fn router_with_jobs(state: SharedState, jobs: crate::jobs::SharedStatus) -> Router {
    router_with_guard(
        state,
        jobs,
        two_bot_discord::ratelimit_guard::process_guard(),
    )
}

pub(crate) fn router_with_guard(
    state: SharedState,
    jobs: crate::jobs::SharedStatus,
    guard: Arc<two_bot_discord::ratelimit_guard::RateLimitGuard>,
) -> Router {
    let state = state.with_backfill_ring(crate::ops_backfill::SharedRing::from_env());
    let readback = crate::event_permission_readback::router(
        state.event_permission_readback.clone(),
        Arc::clone(&state.gateway),
    );
    let music = crate::music_callback::router(
        state.music_callback.clone(),
        Arc::clone(&state.gateway),
        state.database.clone(),
    );
    Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/readyz", get(readyz))
        .route("/version", get(version))
        .merge(crate::ops_backfill::router())
        .with_state((state.clone(), jobs.clone()))
        .layer(axum::Extension(Arc::clone(&guard)))
        .merge(readback)
        .merge(music)
        .merge(crate::metrics_http::router_with_guard(Arc::clone(&guard)))
        // Read-only operator roll-ups; the Worker gates off-container reads
        // behind the scrape bearer, as with `/metrics`.
        .merge(crate::ops_http::router_with_state(state, jobs, guard))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(RedactedHttpMakeSpan)
                .on_failure(
                    |classification: tower_http::classify::ServerErrorsFailureClass,
                     latency: std::time::Duration,
                     span: &tracing::Span| {
                        // (`tracing::event!` needs a constant level, so one
                        // fixed-level event per branch.)
                        use tower_http::classify::ServerErrorsFailureClass as Class;
                        match &classification {
                            Class::StatusCode(code) if *code == StatusCode::SERVICE_UNAVAILABLE => {
                                tracing::debug!(
                                    parent: span,
                                    classification = %classification,
                                    latency_ms = latency.as_millis(),
                                    "response failed"
                                );
                            }
                            _ => {
                                tracing::error!(
                                    parent: span,
                                    classification = %classification,
                                    latency_ms = latency.as_millis(),
                                    "response failed"
                                );
                            }
                        }
                    },
                ),
        )
}

/// Routes the public listener serves; the only paths a span may record.
/// Keep in sync with `router_with_guard`, `metrics_http::router_with_guard`
/// `ops_backfill::router` and `ops_http::router_with_state`.
/// The private event permission readback path is deliberately redacted.
const TRACED_PATHS: [&str; 10] = [
    "/health",
    "/healthz",
    "/readyz",
    "/version",
    "/metrics",
    "/ops/summary",
    "/ops/gateway",
    "/ops/backfill",
    "/ops/backfill/progress",
    "/ops/audit",
];

/// Recorded for every path that is not an exact `TRACED_PATHS` entry.
const REDACTED_PATH: &str = "[REDACTED]";

/// Span factory for the public listener: method plus an allowlisted path only.
///
/// tower-http's default span records the full request URI, query string
/// included, so a misrouted `webhooks/{app}/{token}` path or a `?token=`
/// query would copy a credential into trace storage. Query strings are dropped outright
/// and any path that is not one of the listener's own routes is replaced by a
/// constant marker, so encoded, mixed-case, parameterized and unknown paths
/// never reach a span. Headers are never recorded.
#[derive(Clone, Copy, Debug, Default)]
struct RedactedHttpMakeSpan;

impl<B> MakeSpan<B> for RedactedHttpMakeSpan {
    fn make_span(&mut self, request: &axum::http::Request<B>) -> tracing::Span {
        tracing::debug_span!(
            "request",
            http.request.method = %request.method(),
            http.request.path = %redacted_path(request.uri()),
            request_id = %crate::logging::incoming_request_id(request.headers()),
        )
    }
}

/// Drop the query string and return the path only when it exactly matches a
/// served route (a static string, never the supplied bytes), else the marker.
fn redacted_path(uri: &axum::http::Uri) -> &'static str {
    let path = uri.path();
    TRACED_PATHS
        .iter()
        .copied()
        .find(|route| *route == path)
        .unwrap_or(REDACTED_PATH)
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

#[derive(serde::Serialize)]
pub(crate) struct ReadinessReport {
    #[serde(flatten)]
    pub(crate) health: HealthReport,
    pub(crate) jobs: std::collections::BTreeMap<String, crate::jobs::JobStatus>,
    /// Fixed-vocabulary phase/class plus the failing step and SQLSTATE code of
    /// the last gateway task failure; absent while none has happened. Never
    /// carries error text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gateway_failure: Option<GatewayFailure>,
    pub(crate) build_revision: &'static str,
    pub(crate) build_id: &'static str,
    pub(crate) deploy_id: &'static str,
    pub(crate) statbot_capture_active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gateway_startup: Option<two_bot_core::metrics::GatewayStartup>,
}

/// `/readyz` body: the shared readiness report plus the login check, which
/// only `/readyz` runs.
#[derive(serde::Serialize)]
pub(crate) struct ReadyzReport {
    #[serde(flatten)]
    report: ReadinessReport,
    database_access: DatabaseAccess,
}

/// The bot's own database login checked against the runtime grants. Reported,
/// never gating readiness. Public `/readyz` carries only the verdict, a
/// finding count and the hashed target; the findings go to the log.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub(crate) enum DatabaseAccess {
    Pass { target: String },
    Fail { target: String, findings: usize },
    Unavailable,
}

async fn database_access(state: &SharedState) -> DatabaseAccess {
    let Some(pool) = &state.database else {
        return DatabaseAccess::Unavailable;
    };
    // The check opens its own connection, never the pool's, and a probe that
    // arrives while one runs does not open another.
    let Ok(mut last) = state.database_access_check.try_lock() else {
        return DatabaseAccess::Unavailable;
    };
    if let Some((_, target)) = last
        .passed
        .as_ref()
        .filter(|(at, _)| at.elapsed() < PASSING_LOGIN_CHECK_REUSED_FOR)
    {
        return DatabaseAccess::Pass {
            target: target.clone(),
        };
    }
    let checked = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        two_bot_core::database_roles::verify_login(&pool.connect_options()),
    )
    .await;
    let (access, findings) = match checked {
        Ok(Ok(check)) if check.findings.is_empty() => (
            DatabaseAccess::Pass {
                target: check.target,
            },
            check.findings,
        ),
        Ok(Ok(check)) => (
            DatabaseAccess::Fail {
                target: check.target,
                findings: check.findings.len(),
            },
            check.findings,
        ),
        Ok(Err(error)) => (
            DatabaseAccess::Unavailable,
            vec![format!(
                "check failed: {}",
                crate::db_log::error_code(&error).unwrap_or_else(|| "none".to_owned())
            )],
        ),
        Err(_) => (
            DatabaseAccess::Unavailable,
            vec!["check timed out".to_owned()],
        ),
    };
    last.passed = match &access {
        DatabaseAccess::Pass { target } => Some((tokio::time::Instant::now(), target.clone())),
        _ => None,
    };
    if last.logged.as_ref() != Some(&findings) {
        if findings.is_empty() {
            tracing::info!(msg = "runtime_database_access", verdict = "pass");
        } else {
            let verdict = match access {
                DatabaseAccess::Fail { .. } => "fail",
                _ => "unavailable",
            };
            // A login with no runtime access misses every table: log a sample.
            tracing::warn!(
                msg = "runtime_database_access",
                verdict,
                count = findings.len(),
                findings = %findings.iter().take(20).cloned().collect::<Vec<_>>().join("; "),
            );
        }
        last.logged = Some(findings);
    }
    access
}

pub(crate) fn statbot_capture_writers(
    shard: &ShardState,
    intents: Intents,
) -> Option<[CaptureHealth; 2]> {
    let required = Intents::GUILD_PRESENCES | Intents::GUILD_SCHEDULED_EVENTS;
    if !intents.contains(required) {
        return None;
    }
    shard.capture_guild?;
    Some([
        shard.capture.as_ref()?.health(),
        shard.channel_activity.as_ref()?.health(),
    ])
}

fn statbot_capture_ready(health: &HealthReport, writers: Option<&[CaptureHealth; 2]>) -> bool {
    health.ready() && writers.is_some_and(|writers| writers.iter().all(CaptureHealth::healthy))
}

/// Shared readiness computation for `/readyz` and the read-only `/ops`
/// roll-ups: same ping budget, same component breakdown, same jobs sample.
pub(crate) async fn readiness(
    state: &SharedState,
    jobs: &crate::jobs::SharedStatus,
    token_invalid: bool,
) -> (StatusCode, ReadinessReport) {
    let jobs = jobs.read().await.clone();
    let (code, Json(health)) = readiness_after_ping(&state.gateway, async {
        match &state.database {
            Some(pool) => {
                tokio::time::timeout(std::time::Duration::from_secs(2), two_bot_store::ping(pool))
                    .await
                    .unwrap_or(false)
            }
            None => false,
        }
    })
    .await;
    let (code, health) = with_injected_gateway_failure(code, health, state.gateway_fail_injected);
    let (code, health) = with_token_state(code, health, token_invalid);
    let statbot_capture_active =
        statbot_capture_ready(&health, state.statbot_capture_writers.get());
    let (build_id, deploy_id) = deploy_stamp();
    (
        code,
        ReadinessReport {
            health,
            jobs,
            gateway_failure: state.failure.get(),
            build_revision: BUILD_REVISION,
            build_id,
            deploy_id,
            statbot_capture_active,
            gateway_startup: two_bot_core::metrics::global().gateway_startup(),
        },
    )
}

async fn readyz(
    axum::extract::State((state, jobs)): axum::extract::State<(
        SharedState,
        crate::jobs::SharedStatus,
    )>,
    axum::Extension(guard): axum::Extension<Arc<two_bot_discord::ratelimit_guard::RateLimitGuard>>,
) -> (StatusCode, Json<ReadyzReport>) {
    // Check the login first, so gateway and token state are sampled after it.
    let database_access = database_access(&state).await;
    let (code, report) = readiness(&state, &jobs, guard.snapshot().token_invalid).await;
    (
        code,
        Json(ReadyzReport {
            report,
            database_access,
        }),
    )
}

/// Stamped build identity, always 200: deploy records read what serves
/// without judging readiness. Field names match the deploy record (`sha` is
/// the full commit, the same value `/readyz` calls `build_revision`).
#[derive(serde::Serialize)]
pub(crate) struct VersionReport {
    pub(crate) deploy_id: &'static str,
    pub(crate) sha: &'static str,
    pub(crate) build_id: &'static str,
}

async fn version() -> Json<VersionReport> {
    let (build_id, deploy_id) = deploy_stamp();
    Json(VersionReport {
        deploy_id,
        sha: BUILD_REVISION,
        build_id,
    })
}

/// The staging drill injection reports the real `gateway` component down:
/// same component name and status vocabulary as a parked shard, so the
/// deploy gate sees exactly the not-ready shape it already rolls back on.
/// Off (the default everywhere but a fenced staging drill deploy) the
/// report is returned untouched.
fn with_injected_gateway_failure(
    code: StatusCode,
    mut health: HealthReport,
    injected: bool,
) -> (StatusCode, HealthReport) {
    if !injected {
        return (code, health);
    }
    for (name, status) in &mut health.components {
        if name == "gateway" {
            *status = ComponentStatus::Down;
        }
    }
    (StatusCode::SERVICE_UNAVAILABLE, health)
}

/// A rejected bot token is fatal: surface it as its own readiness component.
fn with_token_state(
    code: StatusCode,
    mut health: HealthReport,
    token_invalid: bool,
) -> (StatusCode, HealthReport) {
    health.components.push((
        "token_invalid".to_owned(),
        if token_invalid {
            ComponentStatus::Down
        } else {
            ComponentStatus::Ready
        },
    ));
    let code = if token_invalid {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        code
    };
    (code, health)
}

async fn readiness_after_ping(
    gateway: &RwLock<GatewayState>,
    ping: impl std::future::Future<Output = bool>,
) -> (StatusCode, Json<HealthReport>) {
    let database_ready = ping.await;
    let report = readiness_report(*gateway.read().await, database_ready);
    let code = if report.ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(report))
}

fn readiness_report(gateway: GatewayState, database_ready: bool) -> HealthReport {
    HealthReport::new(vec![
        ("process".to_owned(), ComponentStatus::Ready),
        ("gateway".to_owned(), gateway.status()),
        (
            "database".to_owned(),
            if database_ready {
                ComponentStatus::Ready
            } else {
                ComponentStatus::Down
            },
        ),
    ])
}

/// Bind before starting the gateway so liveness never waits for Discord.
pub async fn bind(addr: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(msg = "http_listening", addr, "listening");
    Ok(listener)
}

/// Serve until externally stopped or SIGTERM/SIGINT, notifying jobs before draining.
pub async fn serve(
    listener: TcpListener,
    state: SharedState,
    jobs: crate::jobs::SharedStatus,
    shutdown: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    serve_with_shutdown(listener, state, jobs, shutdown, shutdown_signal()).await
}

pub(super) async fn serve_with_shutdown(
    listener: TcpListener,
    state: SharedState,
    jobs: crate::jobs::SharedStatus,
    shutdown: tokio::sync::watch::Sender<bool>,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let gateway = Arc::clone(&state.gateway);
    // Axum spawns the signal future: preserve both the run span and dispatcher.
    // https://docs.rs/axum/0.8.9/src/axum/serve/mod.rs.html
    let router = crate::logging::with_http_context(router_with_jobs(state, jobs));
    axum::serve(listener, router.into_make_service())
        .with_graceful_shutdown(
            async move {
                tokio::select! {
                    biased;
                    _ = shutdown_requested(shutdown.subscribe()) => {},
                    _ = signal => {},
                }
                *gateway.write().await = GatewayState::Draining;
                shutdown.send_replace(true);
                crate::shutdown::exit_on_second_signal();
            }
            .in_current_span()
            .with_current_subscriber(),
        )
        .await?;
    tracing::info!(msg = "shutdown_completed");
    Ok(())
}

/// Observe sticky cancellation, including a stop sent before subscribing or closure.
pub(crate) async fn shutdown_requested(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");

    tokio::select! {
        _ = term.recv() => tracing::info!(msg = "shutdown_started", signal = "SIGTERM", "SIGTERM received; draining"),
        _ = int.recv() => tracing::info!(msg = "shutdown_started", signal = "SIGINT", "SIGINT received; draining"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use std::sync::atomic::Ordering;
    use tower::ServiceExt as _;

    fn state(s: GatewayState) -> SharedState {
        SharedState::new(Arc::new(RwLock::new(s)), None)
    }

    /// Forwards to `upstream`, but stops at the client read that completes
    /// `mark` while `stalled` is set, even when the mark spans reads: a
    /// database that answers everything except the login check. Returns the
    /// local port.
    async fn stall_proxy(upstream: String, mark: &'static [u8], stalled: Arc<AtomicBool>) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (upstream, stalled) = (upstream.clone(), stalled.clone());
                tokio::spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut server_read, mut server_write) = server.into_split();
                    tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                    });
                    let mut buffer = vec![0; 1 << 16];
                    // This read plus the last `mark.len() - 1` bytes before it.
                    let mut recent = Vec::new();
                    loop {
                        let n = client_read.read(&mut buffer).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        recent.extend_from_slice(&buffer[..n]);
                        if stalled.load(Ordering::Relaxed)
                            && recent.windows(mark.len()).any(|w| w == mark)
                        {
                            std::future::pending::<()>().await;
                        }
                        recent.drain(..recent.len().saturating_sub(mark.len() - 1));
                        if server_write.write_all(&buffer[..n]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    async fn readyz_probe(app: Router) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// A stalled login check must not take the bot's pool: bursts of probes at
    /// and above the pool size stay ready, member queries keep working, the
    /// stalled check never reports access, and checks report again once the
    /// stall ends.
    #[tokio::test]
    async fn stalled_login_check_leaves_readiness_and_member_queries_working() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP stalled_login_check: TWO_TEST_DATABASE_URL is not set");
            return;
        };
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .expect("create migrated agent-testdb fixture");
        let direct = db.pool().connect_options();
        let stalled = Arc::new(AtomicBool::new(true));
        let port = stall_proxy(
            format!("{}:{}", direct.get_host(), direct.get_port()),
            b"expected_objects",
            stalled.clone(),
        )
        .await;
        // Plaintext through the proxy, so it can see the check's SQL.
        let options = direct
            .as_ref()
            .clone()
            .host("127.0.0.1")
            .port(port)
            .ssl_mode(sqlx::postgres::PgSslMode::Disable);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(two_bot_store::DB_POOL_MAX)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect_lazy_with(options);
        let app = router(SharedState::new(
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool.clone()),
        ));
        let pool_size = two_bot_store::DB_POOL_MAX as usize;
        for probes in [pool_size, 2 * pool_size] {
            for _ in 0..2 {
                let member = {
                    let pool = pool.clone();
                    tokio::spawn(async move {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(1),
                            sqlx::query("SELECT 1").execute(&pool),
                        )
                        .await
                    })
                };
                let replies =
                    futures_util::future::join_all((0..probes).map(|_| readyz_probe(app.clone())))
                        .await;
                for (status, body) in replies {
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert_eq!(
                        body["database_access"],
                        serde_json::json!({"verdict": "unavailable"})
                    );
                }
                assert!(
                    matches!(member.await, Ok(Ok(Ok(_)))),
                    "member query blocked"
                );
            }
        }
        stalled.store(false, Ordering::Relaxed);
        let (status, body) = readyz_probe(app).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(body["database_access"]["verdict"], "unavailable", "{body}");
        pool.close().await;
        db.close().await.expect("close fixture database");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Login {
        Granted,
        MissingGrant,
        Refused,
    }

    /// The database half of the wire protocol, as far as `/readyz` uses it.
    /// `login` decides what the login check of a new connection finds.
    async fn login_check_database(login: Arc<std::sync::Mutex<Login>>) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const ONE_TEXT_COLUMN: &[u8] =
            b"\0\x01c\0\0\0\0\0\0\0\0\0\0\x19\xff\xff\xff\xff\xff\xff\0\0";

        fn message(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
            out.push(tag);
            out.extend((body.len() as u32 + 4).to_be_bytes());
            out.extend(body);
        }

        fn row(out: &mut Vec<u8>, text: &str) {
            let mut body = vec![0, 1];
            body.extend((text.len() as u32).to_be_bytes());
            body.extend(text.as_bytes());
            message(out, b'D', &body);
        }

        async fn serve(mut client: tokio::net::TcpStream, login: Login) -> std::io::Result<()> {
            let startup = client.read_u32().await? as usize;
            client.read_exact(&mut vec![0; startup - 4]).await?;
            let (mut out, mut sql, mut transaction) = (Vec::new(), String::new(), b'I');
            message(&mut out, b'R', &[0; 4]);
            message(&mut out, b'Z', b"I");
            loop {
                client.write_all(&std::mem::take(&mut out)).await?;
                let tag = client.read_u8().await?;
                let mut body = vec![0; client.read_u32().await? as usize - 4];
                client.read_exact(&mut body).await?;
                match tag {
                    b'Q' => {
                        if body.starts_with(b"BEGIN") {
                            transaction = b'T';
                        } else if body.starts_with(b"ROLLBACK") {
                            transaction = b'I';
                        } else if body.starts_with(b"SELECT 1") {
                            message(&mut out, b'T', ONE_TEXT_COLUMN);
                            row(&mut out, "1");
                        }
                        message(&mut out, b'C', b"OK\0");
                        message(&mut out, b'Z', &[transaction]);
                    }
                    b'P' => {
                        sql = String::from_utf8_lossy(&body).into_owned();
                        message(&mut out, b'1', b"");
                    }
                    b'D' => {
                        let parameters = if sql.contains("$3") { 3_u16 } else { 0 };
                        let mut types = parameters.to_be_bytes().to_vec();
                        types.extend([0, 0, 0, 25].repeat(parameters.into()));
                        message(&mut out, b't', &types);
                        message(&mut out, b'T', ONE_TEXT_COLUMN);
                    }
                    b'B' => message(&mut out, b'2', b""),
                    b'E' => {
                        if sql.contains("sha256") {
                            row(&mut out, "0123456789abcdef");
                        } else if login == Login::MissingGrant {
                            row(&mut out, "missing privilege: public.members/DELETE");
                        }
                        message(&mut out, b'C', b"OK\0");
                    }
                    b'S' => message(&mut out, b'Z', &[transaction]),
                    b'C' => message(&mut out, b'3', b""),
                    _ => return Ok(()),
                }
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let login = *login.lock().unwrap();
                if login != Login::Refused {
                    tokio::spawn(serve(client, login));
                }
            }
        });
        port
    }

    /// Operators approve a migration on this verdict, so one probe's pass must
    /// never answer for the next probe. Losing access never costs readiness.
    #[tokio::test]
    async fn a_login_that_loses_access_never_repeats_an_earlier_pass() {
        let login = Arc::new(std::sync::Mutex::new(Login::Granted));
        let port = login_check_database(login.clone()).await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&format!(
                "postgres://bot@127.0.0.1:{port}/bot?sslmode=disable"
            ))
            .await
            .unwrap();
        let app = router(SharedState::new(
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool),
        ));
        let pass = serde_json::json!({"verdict": "pass", "target": "0123456789abcdef"});
        let fail =
            serde_json::json!({"verdict": "fail", "target": "0123456789abcdef", "findings": 1});
        let unavailable = serde_json::json!({"verdict": "unavailable"});
        for (now, expected) in [
            (Login::Granted, &pass),
            (Login::Refused, &unavailable),
            (Login::Granted, &pass),
            (Login::MissingGrant, &fail),
            (Login::Granted, &pass),
        ] {
            *login.lock().unwrap() = now;
            let (status, body) = readyz_probe(app.clone()).await;
            assert_eq!(&body["database_access"], expected);
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_passing_login_check_is_repeated_for_ten_minutes_and_no_longer() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&format!("postgres://nobody@{closed}/none?sslmode=disable"))
            .unwrap();
        let state = SharedState::new(Arc::new(RwLock::new(GatewayState::Connected)), Some(pool));
        state.database_access_check.lock().await.passed =
            Some((tokio::time::Instant::now(), "0123456789abcdef".to_owned()));
        let app = router(state);
        let access = || async { readyz_probe(app.clone()).await.1["database_access"].clone() };

        tokio::time::advance(std::time::Duration::from_secs(9 * 60)).await;
        assert_eq!(
            access().await,
            serde_json::json!({"verdict": "pass", "target": "0123456789abcdef"})
        );
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        for _ in 0..2 {
            assert_eq!(
                access().await,
                serde_json::json!({"verdict": "unavailable"})
            );
        }
    }

    /// Span-and-event recorder: the shared tracing `Capture` helper keeps
    /// events only, but the HTTP layer carries the URI in span attributes,
    /// so this regression must observe spans too.
    #[derive(Clone, Default)]
    struct SpanRecorder {
        text: Arc<std::sync::Mutex<String>>,
        next_id: Arc<std::sync::atomic::AtomicU64>,
    }

    impl SpanRecorder {
        fn text(&self) -> String {
            self.text.lock().unwrap().clone()
        }

        fn push(&self, line: String) {
            let mut text = self.text.lock().unwrap();
            text.push_str(&line);
            text.push('\n');
        }
    }

    struct RecorderVisit<'a>(&'a mut String);

    impl RecorderVisit<'_> {
        fn push(&mut self, field: &tracing::field::Field, value: String) {
            use std::fmt::Write as _;
            write!(self.0, " {}={value}", field.name()).unwrap();
        }
    }

    impl tracing::field::Visit for RecorderVisit<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.push(field, format!("{value:?}"));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.push(field, format!("{value:?}"));
        }

        fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
            self.push(field, value.to_string());
        }

        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.push(field, value.to_string());
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            self.push(field, value.to_string());
        }

        fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
            self.push(field, value.to_string());
        }

        fn record_error(
            &mut self,
            field: &tracing::field::Field,
            value: &(dyn std::error::Error + 'static),
        ) {
            self.push(field, format!("{value}"));
        }
    }

    impl tracing::Subscriber for SpanRecorder {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let mut line = format!("span {}:{id}", attrs.metadata().name());
            attrs.record(&mut RecorderVisit(&mut line));
            self.push(line);
            tracing::span::Id::from_u64(id)
        }

        fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            let mut line = String::from("record");
            values.record(&mut RecorderVisit(&mut line));
            self.push(line);
        }

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut line = format!(
                "event {} {}",
                event.metadata().level(),
                event.metadata().target()
            );
            event.record(&mut RecorderVisit(&mut line));
            self.push(line);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Credential-shaped request paths and queries must never reach trace
    /// spans or log events through the public listener, at any level, and
    /// the listener's routing and status codes must be unchanged.
    #[test]
    fn http_trace_spans_never_carry_request_paths() {
        const SENTINELS: [&str; 6] = [
            "fixture-webhook-token",
            "fixture-interaction-token",
            "fixture-unknown-segment",
            "fixture-query-secret",
            "fixture-header-secret",
            "fixture-encoded-token",
        ];
        const METRICS_URI: &str = "/metrics?token=fixture-query-secret";
        let cases: [(&str, StatusCode); 17] = [
            (
                "/readyz?token=fixture-query-secret",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            ("/health?key=fixture-query-secret", StatusCode::OK),
            ("/healthz", StatusCode::OK),
            ("/version?token=fixture-query-secret", StatusCode::OK),
            ("/hooks/twitch", StatusCode::NOT_FOUND),
            (
                "/api/webhooks/1/fixture-webhook-token",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/WebHooks/1/fixture-webhook-token",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/%77ebhooks/1/fixture-webhook-token",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/webhooks%2F1%2Ffixture-encoded-token",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/interactions/fixture-interaction-token/callback",
                StatusCode::NOT_FOUND,
            ),
            ("/fixture-unknown-segment", StatusCode::NOT_FOUND),
            ("/health/fixture-unknown-segment", StatusCode::NOT_FOUND),
            (
                "/nope?token=fixture-query-secret&k=fixture-encoded-token",
                StatusCode::NOT_FOUND,
            ),
            ("/Health", StatusCode::NOT_FOUND),
            (METRICS_URI, StatusCode::OK),
            ("/ops/backfill/progress", StatusCode::UNAUTHORIZED),
            ("/ops/summary?token=fixture-query-secret", StatusCode::OK),
        ];
        let recorder = SpanRecorder::default();
        tracing::subscriber::with_default(recorder.clone(), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let app = router(state(GatewayState::Unconfigured));
                for (uri, expected) in cases {
                    let response = app
                        .clone()
                        .oneshot(
                            Request::builder()
                                .uri(uri)
                                .header("authorization", "Bearer fixture-header-secret")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), expected, "request status changed");
                    let body_limit = if uri == METRICS_URI {
                        crate::metrics_http::MAX_TEST_SCRAPE_BYTES
                    } else {
                        65_536
                    };
                    let _ = axum::body::to_bytes(response.into_body(), body_limit)
                        .await
                        .unwrap();
                }
                tracing::debug!("capture remains active");
            });
        });
        let text = recorder.text();
        assert!(
            text.contains("capture remains active"),
            "recorder saw no events"
        );
        assert!(text.contains("span request"), "http trace span missing");
        assert!(text.contains("http.request.method=GET"), "method missing");
        for known in [
            "/health",
            "/healthz",
            "/readyz",
            "/version",
            "/metrics",
            "/ops/summary",
        ] {
            assert!(
                text.lines().any(|line| {
                    line.split_whitespace()
                        .any(|field| field == format!("http.request.path={known}"))
                }),
                "known route missing: {known}"
            );
        }
        let spans = text
            .lines()
            .filter(|l| l.starts_with("span request"))
            .count();
        let marked = text
            .lines()
            .filter(|line| {
                line.split_whitespace()
                    .any(|field| field == "http.request.path=[REDACTED]")
            })
            .count();
        assert_eq!(spans, cases.len(), "one span per request");
        assert_eq!(marked, 10, "unknown paths must carry the marker");
        for secret in SENTINELS {
            assert!(!text.contains(secret), "credential reached traces");
        }
    }

    #[tokio::test]
    async fn readyz_reports_fatal_bot_token_while_health_stays_live() {
        let guard = Arc::new(
            two_bot_discord::ratelimit_guard::RateLimitGuard::new(Default::default()).unwrap(),
        );
        guard.observe_status(401, true);
        let state = state(GatewayState::Connected);
        let app = router_with_guard(state, crate::jobs::statuses(&[], true), guard);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["statbot_capture_active"], false);
        assert_eq!(
            value["database_access"],
            serde_json::json!({"verdict": "unavailable"})
        );
        assert!(value["components"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(["token_invalid", "down"])));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn report_is_ready_only_with_gateway_and_database() {
        assert!(readiness_report(GatewayState::Connected, true).ready());
        assert!(!readiness_report(GatewayState::Connected, false).ready());
        assert!(!readiness_report(GatewayState::Unconfigured, true).ready());
        assert!(!readiness_report(GatewayState::Draining, true).ready());
    }

    #[tokio::test]
    async fn readiness_probe_cannot_publish_a_pre_drain_snapshot() {
        for stopped in [GatewayState::Draining, GatewayState::Armed] {
            let gateway = RwLock::new(GatewayState::Connected);
            let (release, wait) = tokio::sync::oneshot::channel();
            let response = readiness_after_ping(&gateway, async { wait.await.unwrap() });
            futures_util::pin_mut!(response);
            assert!(futures_util::poll!(&mut response).is_pending());
            *gateway.write().await = stopped;
            release.send(true).unwrap();
            let (code, report) = response.await;
            assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
            assert!(!report.0.ready());
        }
    }

    #[test]
    fn gateway_failure_injection_fence_needs_staging_marker_and_exact_one() {
        for (deploy_env, injection, active) in [
            (None, None, false),
            (Some("staging"), None, false),
            (None, Some("1"), false),
            (Some("production"), Some("1"), false),
            (Some("Staging"), Some("1"), false),
            (Some("staging "), Some("1"), false),
            (Some(""), Some("1"), false),
            (Some("staging"), Some("0"), false),
            (Some("staging"), Some("true"), false),
            (Some("staging"), Some(""), false),
            (Some("staging"), Some("1 "), false),
            (Some("staging"), Some("1"), true),
        ] {
            assert_eq!(
                gateway_failure_injection_active(deploy_env, injection),
                active,
                "deploy_env={deploy_env:?} injection={injection:?}"
            );
        }
    }
}
