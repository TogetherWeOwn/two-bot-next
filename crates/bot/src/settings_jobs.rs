//! `guild_settings` hot reload: the 15 s version poll on the job supervisor
//! (TOG-10898). Legacy polls the transactional revision every
//! [`POLL_SECONDS`] and swaps `liveCfg` when it moves; here the swap target is
//! a `watch`-published `Arc<SettingsCache>` behind [`live`], so feature
//! runtimes (automod lists, raid thresholds, channel IDs) read the latest
//! snapshot without waiting for database work or cache construction and never
//! see a half-rebuilt cache.
//!
//! Each tick GETs the /ops record first, then checks the guild revision. A row
//! count reconciles startup, revision changes, recovery, and periodic checks.
//! A malformed snapshot (empty `guild_id`/`key`, duplicate `(guild_id, key)` —
//! impossible under the table PK but not under a hand-edited or restored row
//! set) is refused whole: the previous snapshot stays published and the tick
//! fails as [`ErrorClass::Configuration`].
//!
//! Applied swaps log `settings_applied {version, keys}` — key names only —
//! plus one `setting_changed` per hot key with from/to, one
//! `settings_restart_required` per cold key (stored, never hot-applied), and
//! one `setting_ignored_not_applied` per env-only/unknown row.

use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use sqlx::PgPool;
use tokio::sync::{watch, Mutex, OnceCell};
use two_bot_core::settings::{
    live_channel, IgnoreReason, LiveSettings, LiveSettingsWriter, RefreshReport, SettingsSnapshot,
    POLL_SECONDS,
};
use two_bot_cutover::settings::{SettingsRevision, SettingsStore};

use crate::jobs::{self, ErrorClass, Job};

pub const NAME: &str = "settings";

/// Bounded attempt budget: far under the 15 s cadence so a wedged poll can
/// never starve the next one.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The process-wide reader published by the first registered poll job.
/// `serve` runs once per process; a second registration keeps the first.
static LIVE: OnceLock<LiveSettings> = OnceLock::new();

/// Latest published settings snapshot for feature runtimes, or `None` while
/// the poll job is unregistered/parked (gateway prerequisites missing). A
/// `Some` reader before the first successful poll sees the empty revision-0
/// cache, so lookups fall through to the environment either way.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn live() -> Option<LiveSettings> {
    LIVE.get().cloned()
}

static READ: OnceLock<watch::Sender<bool>> = OnceLock::new();

/// Announce the poll job. The gateway starts before the job is registered, and
/// [`first_read`] must not take that for a process without one.
pub fn will_poll() -> watch::Sender<bool> {
    READ.get_or_init(|| watch::Sender::new(false)).clone()
}

pub async fn first_read() {
    if let Some(read) = READ.get() {
        let _ = read.subscribe().wait_for(|read| *read).await;
    }
}

/// The supervised job: fixed-phase `POLL_SECONDS` cadence, jittered start,
/// per-attempt [`TIMEOUT`], panic-isolated by the supervisor like every job.
/// It reads through `open`, so one small query does not keep its own connection.
#[must_use]
pub fn job_on(database_url: &str, open: Option<PgPool>) -> Job {
    let poll = Arc::new(Poll::new(database_url, open));
    let cadence = cadence();
    Job {
        name: NAME,
        cadence,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(cadence, rand::random()),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let poll = Arc::clone(&poll);
            Box::pin(async move { poll.tick().await })
        }),
    }
}

/// [`job_on`] with a connection of its own.
#[cfg(test)]
pub fn job(database_url: &str) -> Job {
    job_on(database_url, None)
}

/// Cadence overrides are compiled only into tests, never the deployed binary.
fn cadence() -> Duration {
    #[cfg(test)]
    if let Some(millis) = std::env::var("TWO_TEST_SETTINGS_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
    {
        return Duration::from_millis(millis);
    }
    Duration::from_secs(POLL_SECONDS)
}

struct Poll {
    url: String,
    /// Without an open pool, connected on the first tick so a parked/misconfigured
    /// process never opens one.
    pool: OnceCell<PgPool>,
    guild: Mutex<GuildPoll>,
    read: watch::Sender<bool>,
}

/// Bound detection of count drift even if the revision row survives unchanged.
const COUNT_INTERVAL: Duration = Duration::from_secs(10 * 60);

struct GuildPoll {
    writer: LiveSettingsWriter,
    last_count: Option<(SettingsRevision, Instant)>,
}

impl Poll {
    fn new(url: &str, open: Option<PgPool>) -> Self {
        let (writer, reader) = live_channel();
        let _ = LIVE.set(reader);
        Self {
            url: url.to_owned(),
            pool: OnceCell::new_with(open),
            guild: Mutex::new(GuildPoll {
                writer,
                last_count: None,
            }),
            read: will_poll(),
        }
    }

    #[cfg(test)]
    fn with_pool(pool: PgPool) -> (Self, LiveSettings) {
        let (writer, reader) = live_channel();
        let cell = OnceCell::new();
        assert!(cell.set(pool).is_ok(), "fresh OnceCell");
        (
            Self {
                url: String::new(),
                pool: cell,
                guild: Mutex::new(GuildPoll {
                    writer,
                    last_count: None,
                }),
                read: watch::Sender::new(false),
            },
            reader,
        )
    }

    async fn tick(&self) -> Result<(), ErrorClass> {
        let fetched = poll_ops_record().await;
        let ops_known = !matches!(fetched, Some(Err(_)));
        if let Some(fetched) = fetched {
            let mut guild = self.guild.lock().await;
            let outcome = guild
                .writer
                .apply_ops(fetched.as_ref().ok(), Instant::now());
            log_ops(&outcome, fetched.as_ref().err());
        }
        let pool = self
            .pool
            .get_or_try_init(|| async {
                let db =
                    two_bot_cutover::connect(&self.url, two_bot_cutover::DB_POOL_MAX_DEFAULT, true)
                        .await
                        .map_err(|_| ErrorClass::Database)?;
                Ok::<_, ErrorClass>(db.pool().clone())
            })
            .await?;
        self.guild.lock().await.tick(pool, Instant::now()).await?;
        if ops_known {
            self.read.send_replace(true);
        }
        Ok(())
    }
}

impl GuildPoll {
    async fn tick(&mut self, pool: &PgPool, now: Instant) -> Result<(), ErrorClass> {
        // Take the reads' normal table locks together. Yield the feature connection
        // well before the 2s readiness and 2.5s admission deadlines if DDL blocks
        // either table. The supervisor still bounds the whole poll to TIMEOUT.
        let mut tx = loop {
            match pool
                .begin_with(
                    "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY;
                     SET LOCAL lock_timeout = '500ms';
                     LOCK TABLE guild_settings_revision, guild_settings IN ACCESS SHARE MODE",
                )
                .await
            {
                Ok(tx) => break tx,
                Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("55P03") => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(_) => return Err(ErrorClass::Database),
            }
        };
        if let Some((checked, at)) = self
            .last_count
            .take()
            .filter(|(_, at)| now.duration_since(*at) < COUNT_INTERVAL)
        {
            let current = SettingsStore::poll_revision_on(&mut *tx)
                .await
                .map_err(|_| ErrorClass::Database)?;
            if current == checked {
                tx.commit().await.map_err(|_| ErrorClass::Database)?;
                self.last_count = Some((checked, at));
                return Ok(());
            }
        }
        tracing::info!("settings_count_poll");
        let (checked, rows) = SettingsStore::poll_counted_revision_on(&mut *tx)
            .await
            .map_err(|_| ErrorClass::Database)?;
        if self.writer.needs_refresh(checked.revision, rows) {
            let snapshot = SettingsStore::load_snapshot_in(tx)
                .await
                .map_err(|_| ErrorClass::Database)?;
            if let Err(reason) = validate_snapshot(&snapshot) {
                tracing::error!(reason, "settings_snapshot_rejected");
                return Err(ErrorClass::Configuration);
            }
            log_applied(&self.writer.publish(&snapshot));
        } else {
            tx.commit().await.map_err(|_| ErrorClass::Database)?;
        }
        self.last_count = Some((checked, now));
        Ok(())
    }
}

/// Fetch one /ops record, or `None` when the layer is disabled (no URL).
/// Fetch failures resolve to `Some(Err(..))` so the writer can age the last
/// good record toward expiry; only a missing URL skips the apply.
///
/// The URL is process-global per tick. Threaded lib-test sweeps must run
/// the env-mutating ops acceptance case separately from the supervised
/// guild poll (fixture DDL locks do not isolate test bodies). Nextest uses
/// per-test processes; the authenticated wiring probe also owns a child
/// process so its URL and token cannot leak into another poll.
async fn poll_ops_record(
) -> Option<Result<two_bot_core::settings::OpsRecord, two_bot_core::ops_fetch::OpsFetchError>> {
    let Some(url) = two_bot_core::ops_fetch::ops_url_from_env() else {
        if std::env::var(two_bot_core::ops_fetch::OPS_CONFIG_URL_ENV).is_ok() {
            tracing::warn!("ops_config_url_invalid");
        }
        return None;
    };
    let token = two_bot_core::ops_fetch::ops_token_from_env();
    Some(
        two_bot_core::ops_fetch::fetch_ops_record(
            &url,
            token.as_deref(),
            two_bot_core::ops_fetch::OPS_FETCH_TIMEOUT,
        )
        .await,
    )
}

/// Spec-named ops lines (Slice 0a): `ops_overrides_applied` per applied
/// epoch with key names only, plus the stale/expiry/fetch-failure lines.
/// Heartbeats and transparent reads stay silent. Values never render.
fn log_ops(
    outcome: &two_bot_core::settings::OpsApplyOutcome,
    fetch_error: Option<&two_bot_core::ops_fetch::OpsFetchError>,
) {
    use two_bot_core::settings::OpsApplyOutcome as Outcome;
    match outcome {
        Outcome::Applied { epoch, keys } => {
            tracing::info!(epoch, keys = ?keys, "ops_overrides_applied");
        }
        Outcome::Heartbeat { .. } | Outcome::Transparent => {}
        Outcome::StaleIgnored { epoch, current } => {
            tracing::warn!(epoch, current, "ops_overrides_stale_epoch");
        }
        Outcome::FetchFailedKeptGood => {
            if let Some(error) = fetch_error {
                tracing::warn!(error = %error, "ops_overrides_fetch_failed");
            }
        }
        Outcome::Expired => {
            tracing::warn!("ops_overrides_expired");
        }
    }
}

/// The PK makes duplicates impossible and NOT NULL keeps the columns
/// present, but nothing stops a hand-edited or restored row from carrying an
/// empty `guild_id`/`key`, and nothing proves the snapshot came from this
/// schema at all. Check before trusting the rebuild.
fn validate_snapshot(snapshot: &SettingsSnapshot) -> Result<(), &'static str> {
    let mut seen = HashSet::with_capacity(snapshot.rows.len());
    for row in &snapshot.rows {
        if row.guild_id.is_empty() || row.key.is_empty() {
            return Err("empty guild_id or key");
        }
        if !seen.insert((&row.guild_id, &row.key)) {
            return Err("duplicate guild_id/key pair");
        }
    }
    Ok(())
}

/// Spec-named change lines (TOG-10898): `settings_applied` once per published
/// swap with key names only — never values of secret-class keys — then the
/// per-class detail lines.
fn log_applied(report: &RefreshReport) {
    if !report.changed {
        return;
    }
    let mut keys: Vec<&str> = report
        .hot
        .iter()
        .map(|change| change.key.as_str())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    tracing::info!(version = report.to_revision, keys = ?keys, "settings_applied");
    for change in &report.hot {
        tracing::info!(
            key = change.key.as_str(),
            guild_id = change.guild_id.as_str(),
            from = change.old.as_deref().unwrap_or("(unset)"),
            to = change.new.as_deref().unwrap_or("(unset)"),
            "setting_changed"
        );
    }
    for change in &report.cold {
        tracing::info!(
            key = change.key.as_str(),
            guild_id = change.guild_id.as_str(),
            "settings_restart_required"
        );
    }
    for ignored in &report.ignored {
        let reason = match ignored.reason {
            IgnoreReason::EnvOnly => "env_only",
            IgnoreReason::Unknown => "unknown",
        };
        tracing::warn!(
            key = ignored.key.as_str(),
            guild_id = ignored.guild_id.as_str(),
            reason,
            "setting_ignored_not_applied"
        );
    }
}

#[cfg(test)]
#[path = "settings_consumer_wiring_tests.rs"]
mod consumer_wiring_tests;

#[cfg(test)]
#[path = "settings_jobs_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "settings_trio_live_log_acceptance_tests.rs"]
mod trio_live_log_acceptance_tests;

#[cfg(test)]
#[path = "settings_community_live_log_acceptance_tests.rs"]
mod community_live_log_acceptance_tests;

#[cfg(test)]
mod ops_log_tests {
    use super::*;

    #[tokio::test]
    async fn ops_env_bearer_reaches_authenticated_poll() {
        use two_bot_core::ops_fetch::{OpsFetchError, OPS_CONFIG_TOKEN_ENV, OPS_CONFIG_URL_ENV};

        const CHILD_MODE: &str = "OPS_FETCH_WIRING_MODE";
        const TEST_NAME: &str =
            "settings_jobs::ops_log_tests::ops_env_bearer_reaches_authenticated_poll";
        let Ok(mode) = std::env::var(CHILD_MODE) else {
            for mode in ["unset", "empty", "set"] {
                let output = tokio::task::spawn_blocking(move || {
                    let mut command = std::process::Command::new(
                        std::env::current_exe().expect("test executable"),
                    );
                    command
                        .args([TEST_NAME, "--exact", "--nocapture"])
                        .env(CHILD_MODE, mode)
                        .env_remove(OPS_CONFIG_TOKEN_ENV);
                    match mode {
                        "empty" => {
                            command.env(OPS_CONFIG_TOKEN_ENV, "");
                        }
                        "set" => {
                            command.env(OPS_CONFIG_TOKEN_ENV, "fixture-token");
                        }
                        _ => {}
                    }
                    command.output().expect("isolated ops poll probe")
                })
                .await
                .expect("probe task");
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "isolated ops poll probe ({mode}) failed: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("authenticated ops mock");
        let url = format!(
            "http://{}/ops/config",
            listener.local_addr().expect("mock address")
        );
        let app = axum::Router::new().route(
            "/ops/config",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                use axum::response::IntoResponse;
                if headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    != Some("Bearer fixture-token")
                {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                axum::Json(serde_json::json!({
                    "epoch": 7,
                    "overrides": {"TWO_AUTOMOD_MENTION_LIMIT": "9"},
                    "deploymentId": "mock-ops-deployment",
                    "baseline": {},
                    "enforcement": "pending",
                }))
                .into_response()
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock serve");
        });
        std::env::set_var(OPS_CONFIG_URL_ENV, url);
        let fetched = poll_ops_record().await.expect("configured ops fetch");
        if mode == "set" {
            let record = fetched.expect("env bearer authenticates the production poll");
            assert_eq!(record.epoch, 7);
            assert_eq!(
                record
                    .overrides
                    .get("TWO_AUTOMOD_MENTION_LIMIT")
                    .map(String::as_str),
                Some("9")
            );
        } else {
            assert_eq!(fetched, Err(OpsFetchError::Status(401)));
        }
        server.abort();
    }
}
