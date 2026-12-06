//! Runtime adapters for the three existing website-contract domains, plus the
//! `guild_settings` hot-reload poll registered alongside them (TOG-10898).

use std::{collections::HashMap, sync::Arc, time::Duration};

use serde_json::Value;
use sqlx::PgPool;
use tokio::{
    sync::{watch, Mutex, OnceCell},
    time::Instant,
};
use two_bot_core::{
    backup::guild_config::LIVE_GUILD_ID,
    build_community_snapshot, build_counter_reading,
    database_tls::{self, TlsPolicy},
    diagnose_rank_roles, match_rank_roles, normalize_events, now_iso, plan_rank_heal,
    read_raid_windows, replace_events, write_counter, write_rank_snapshot, Config, JobGate,
    RankHeal, RankKey, RankRole, RankRungProblem, RawScheduledEvent, RosterMember,
    ScheduledEventsSkip, WebsiteStoreError, LIVE_COUNTER_INTERVAL_MS, RANK_SNAPSHOT_INTERVAL_MS,
    SCHEDULED_EVENTS_INTERVAL_MS,
};
use two_bot_discord::executor::{ActionExecutor, DiscordError};
use two_bot_discord::internal_events::canonical_snowflake;

use crate::{
    activation::BootActivation,
    audit_runtime, community_jobs, feed_jobs,
    jobs::{self, ErrorClass, Job},
    member_runtime::{self, MemberRuntime},
    roster_watch::RosterWatch,
    scheduled_jobs,
    self_role_handlers::{SelfRoleService, RECOVERY_JOB_NAME},
    server,
    voice_snapshot::heat,
};

/// Every supervised job name, in `/readyz` order. The settings poll needs
/// only the database, so it is registered separately from the REST-backed
/// jobs below.
pub const NAMES: [&str; 4] = [
    "counter",
    "rank",
    "scheduled_events",
    crate::settings_jobs::NAME,
];

#[cfg(test)]
#[path = "website_jobs_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "website_snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "website_rank_repair_acceptance_tests.rs"]
mod rank_repair_acceptance_tests;

#[cfg(test)]
#[path = "website_idle_scan_tests.rs"]
mod idle_scan_tests;

#[cfg(test)]
#[path = "website_event_identity_acceptance_tests.rs"]
mod event_identity_acceptance_tests;

#[cfg(test)]
#[path = "website_jobgate_acceptance_tests.rs"]
mod jobgate_acceptance_tests;

#[cfg(test)]
#[path = "website_events_dispatch_tests.rs"]
mod events_dispatch_tests;

#[cfg(test)]
#[path = "website_cadence_sim_tests.rs"]
mod cadence_sim_tests;

#[derive(Clone, Copy)]
pub enum Kind {
    Counter,
    Rank,
    Events,
}

impl Kind {
    /// Whole-tick Events entry point with [`JobGate`] single-flight: a tick
    /// that cannot acquire the gate skips at once (`Ok`, no fetch, no
    /// publish, no queue, no error); otherwise the guard is held across the
    /// delegated tick, so overlapping ticks cannot both run. Counter and rank
    /// ticks never take this path.
    pub(crate) async fn run_events_tick(
        pool: &PgPool,
        rest: &ActionExecutor,
        guild: &str,
        observation: &ObservationLane,
        shutdown: &watch::Receiver<bool>,
        rank_heal: bool,
        gate: &JobGate,
    ) -> Result<(), ErrorClass> {
        let Some(_guard) = gate.try_acquire() else {
            return Ok(());
        };
        snapshot_once(
            Kind::Events,
            pool,
            rest,
            guild,
            observation,
            shutdown,
            RankLadderConfig::ByName { rank_heal },
        )
        .await
    }
}

/// Cadence overrides are compiled only into tests, never the deployed binary.
fn cadence(kind: Kind) -> Duration {
    let millis = match kind {
        Kind::Counter => LIVE_COUNTER_INTERVAL_MS,
        Kind::Rank => RANK_SNAPSHOT_INTERVAL_MS,
        Kind::Events => SCHEDULED_EVENTS_INTERVAL_MS,
    };
    #[cfg(test)]
    let millis = {
        let name = match kind {
            Kind::Counter => "TWO_TEST_COUNTER_INTERVAL_MS",
            Kind::Rank => "TWO_TEST_RANK_INTERVAL_MS",
            Kind::Events => "TWO_TEST_EVENTS_INTERVAL_MS",
        };
        std::env::var(name)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(millis)
    };
    Duration::from_millis(millis)
}

/// Share one startup phase so each rank deadline follows a counter deadline.
/// The short lead lets the counter enter the publication lane first even when
/// the supervisors are scheduled separately.
///
/// Events run half a counter period after the counter. Every job used to draw
/// its own start in the same 5 s window, so the 10-minute events GET landed
/// beside the counter/rank requests at every tick; a draw that overlapped did
/// so for the whole process (HOME-REST-BLOCKED-ATTR: 31 of 417 token-wide
/// admissions blocked). Because the events cadence is a whole multiple of the
/// counter cadence, the half-period offset keeps the three jobs on separate
/// lane windows at every deadline.
fn website_tick_schedules(roster_sample: u64) -> [(Kind, Duration, Duration); 3] {
    let counter = cadence(Kind::Counter);
    let rank = cadence(Kind::Rank);
    let events = cadence(Kind::Events);
    let jitter_bound = counter.min(rank).min(Duration::from_secs(5));
    let counter_lead = Duration::from_secs(1).min(jitter_bound / 4);
    let phase = jobs::startup_jitter(jitter_bound - counter_lead, roster_sample);
    [
        (Kind::Counter, counter, phase),
        (Kind::Rank, rank, phase + counter_lead),
        (Kind::Events, events, phase + counter / 2),
    ]
}

/// A rank tick that must decide to grant roles needs a roster at most this old.
const MAX_SHARED_ROSTER_AGE: Duration = Duration::from_secs(10);

/// While no member change is signalled, a scanned roster is reused for this
/// long, then the counter reconciles with one scan: at most 96 scans a day.
pub(crate) const ROSTER_RECONCILE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// The roster one tick read; `generation` was read before its first request.
pub(crate) struct CounterRoster {
    pub(crate) guild: String,
    pub(crate) started_at: Instant,
    pub(crate) generation: u64,
    pub(crate) members: Vec<RosterMember>,
}

impl CounterRoster {
    fn is_current(&self, guild: &str, now: Instant, generation: u64) -> bool {
        self.guild == guild
            && self.generation == generation
            && now.saturating_duration_since(self.started_at) < ROSTER_RECONCILE_INTERVAL
    }
}

/// The shared counter/rank lane and the watch that says if its roster is current.
pub(crate) struct ObservationLane {
    roster: Mutex<Option<CounterRoster>>,
    watch: &'static RosterWatch,
}

impl ObservationLane {
    pub(crate) fn with_watch(initial: Option<CounterRoster>, watch: &'static RosterWatch) -> Self {
        Self {
            roster: Mutex::new(initial),
            watch,
        }
    }

    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, Option<CounterRoster>> {
        self.roster.lock().await
    }
}

#[cfg(test)]
impl Default for ObservationLane {
    fn default() -> Self {
        Self::with_watch(None, Box::leak(Box::new(RosterWatch::default())))
    }
}

/// Page the roster, stamping the watch generation first so a member change
/// during the scan leaves the result stale. `None`: truncated at the budget.
async fn scan_roster(
    kind: Kind,
    rest: &ActionExecutor,
    guild: &str,
    lane: &ObservationLane,
) -> Result<Option<CounterRoster>, ErrorClass> {
    let generation = lane.watch.generation();
    let started_at = Instant::now();
    match roster(rest, guild, BOT_FLOOR_MAX_PAGES).await? {
        RosterScan::Complete(members) => Ok(Some(CounterRoster {
            guild: guild.to_owned(),
            started_at,
            generation,
            members,
        })),
        RosterScan::Truncated => {
            let job = if matches!(kind, Kind::Counter) {
                "counter"
            } else {
                "rank"
            };
            tracing::warn!(
                job,
                "roster truncated at the page budget; publication skipped"
            );
            Ok(None)
        }
    }
}

/// Shared REST/DB context: website jobs also read `observation`; the community
/// jobs in [`crate::community_jobs`] reuse the pool, executor and guild but
/// hold their own lanes.
pub(crate) struct Context {
    pub(crate) url: String,
    pub(crate) pool: OnceCell<PgPool>,
    pub(crate) rest: ActionExecutor,
    pub(crate) guild: String,
    observation: ObservationLane,
    events_gate: JobGate,
}

impl Context {
    pub(crate) async fn pool(&self) -> Result<&PgPool, ErrorClass> {
        self.pool
            .get_or_try_init(|| async {
                let db = two_bot_cutover::connect(
                    &self.url,
                    two_bot_cutover::DB_POOL_MAX_DEFAULT,
                    true, // Operator provisions migrations/views; runtime is DML-only.
                )
                .await
                .map_err(|_| ErrorClass::Database)?;
                Ok(db.pool().clone())
            })
            .await
    }

    /// One supervised website tick: Events ticks run through the shared
    /// [`JobGate`] single-flight entry point, so overlapping Events ticks
    /// cannot both run; every other kind runs direct via [`run_once`] and
    /// never touches the gate. The scheduler closure calls this instead of
    /// branching itself, so the routing stays unit-testable next to the tick
    /// it guards.
    async fn run_tick(
        &self,
        kind: Kind,
        shutdown: &watch::Receiver<bool>,
        rank_heal: bool,
    ) -> Result<(), ErrorClass> {
        if matches!(kind, Kind::Events) {
            return Kind::run_events_tick(
                self.pool().await?,
                &self.rest,
                &self.guild,
                &self.observation,
                shutdown,
                rank_heal,
                &self.events_gate,
            )
            .await;
        }
        run_once(
            kind,
            self.pool().await?,
            &self.rest,
            &self.guild,
            &self.observation,
            shutdown,
            rank_heal,
        )
        .await
    }
}

#[cfg(test)]
impl Context {
    /// Test-only constructor for sibling test modules, which cannot name the
    /// private `observation`/`events_gate` fields. Pre-seeds the pool cell with
    /// the caller's pool so offline tests never dial. Never compiled into the
    /// deployed binary.
    pub(crate) fn for_tests(
        url: String,
        pool: PgPool,
        rest: ActionExecutor,
        guild: String,
    ) -> Self {
        let cell = OnceCell::new();
        cell.set(pool).expect("seed the pool cell");
        Self {
            url,
            pool: cell,
            rest,
            guild,
            observation: ObservationLane::default(),
            events_gate: JobGate::default(),
        }
    }
}

/// Fallback cancellation if the HTTP owner is dropped before graceful cleanup.
struct Shutdown(watch::Sender<bool>);
impl Drop for Shutdown {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// `self_roles` is the ONE boot-composed service Arc also injected into gateway
/// dispatch; recovery joins the existing supervisor, never another feature service.
fn governed_executor(
    token: &str,
    proxy: Option<String>,
    pool: PgPool,
) -> Result<ActionExecutor, String> {
    let admission = two_bot_core::send_admission::PgSendAdmission::new(pool, token)
        .map_err(|error| error.to_string())?;
    ActionExecutor::with_admission(token.to_owned(), proxy, Arc::new(admission))
}

/// Send-admission pool shape: max 2 + 15 s statement timeout (store parity)
/// with a 10 s acquire timeout. One shared helper for the website jobs, the
/// preflight `admission_transport` and the commands CLI `executor`
/// (threat-model F6).
pub(crate) const ADMISSION_POOL_MAX: u32 = 2;
pub(crate) const ADMISSION_STATEMENT_TIMEOUT_MS: u64 = two_bot_store::STATEMENT_TIMEOUT_MS;
pub(crate) const ADMISSION_ACQUIRE_TIMEOUT_SECS: u64 = two_bot_store::pool::ACQUIRE_TIMEOUT_SECS;

/// Read the one TLS policy setting; an unset value is `Required`.
pub(crate) fn admission_tls_policy_from_env() -> Result<TlsPolicy, &'static str> {
    let value = std::env::var_os(database_tls::POLICY_SETTING);
    // A non-UTF-8 value parses as "" and is refused like any unknown value.
    TlsPolicy::from_setting(value.as_ref().map(|v| v.to_str().unwrap_or("")))
}

/// [`admission_pool`] with an explicit TLS policy (tests pass `LocalOnly`).
/// Lazy, so refusal cases are hermetic (no socket) and the happy path asserts
/// `pool.size() == 0`. The acquire timeout bounds the later wires.
pub(crate) fn admission_pool_with_tls(url: &str, tls: TlsPolicy) -> Result<PgPool, &'static str> {
    two_bot_store::pool::connect_lazy_pool_with_tls(url, tls, ADMISSION_POOL_MAX).map_err(|error| {
        match error {
            two_bot_store::ConnectError::Tls(message) => message,
            _ => "invalid admission authority",
        }
    })
}

/// Test double: a `LocalOnly` admission pool that gives up on a refused port
/// after a second instead of the production acquire bound.
#[cfg(test)]
pub(crate) fn refused_admission_pool(url: &str) -> Result<PgPool, &'static str> {
    let pool = admission_pool_with_tls(url, TlsPolicy::LocalOnly)?;
    Ok(pool
        .options()
        .clone()
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy_with((*pool.connect_options()).clone()))
}

fn admission_pool(url: &str) -> Result<PgPool, String> {
    let tls =
        admission_tls_policy_from_env().map_err(|_| "invalid admission authority".to_owned())?;
    admission_pool_with_tls(url, tls).map_err(|_| "invalid admission authority".to_owned())
}

/// Boot-composed single call: the parameters are the full supervised
/// surface (config, listener, gateway, shutdown plus one slot per consumer).
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    config: &Config,
    listener: tokio::net::TcpListener,
    gateway: server::SharedState,
    shutdown: watch::Sender<bool>,
    self_roles: Option<Arc<SelfRoleService>>,
    automod: crate::automod_gateway::Slot,
    receiver: Option<crate::internal_action_http::BoundReceiver>,
    eventsub_receiver: Option<crate::eventsub_http::BoundEventsubReceiver>,
    member: Option<Arc<MemberRuntime>>,
    voice_cache: Arc<two_bot_discord::SharedCache>,
) -> std::io::Result<()> {
    let mut registered = Vec::new();
    let mut parked = Vec::new();
    // The same token-derived identity the router and gateway fence use, so a
    // job that posts under the bot identity cannot outrun a refused capability.
    let activation = BootActivation::from_config(config);
    if let Ok((token, url, guild)) = crate::gateway_prerequisites(config) {
        // The settings poll is DB-only: register it before REST construction
        // so a bad DISCORD_API_BASE cannot park hot reload.
        registered.push(crate::settings_jobs::job(url));
        // Lazy connection preserves parked/startup behavior; every wire attempt
        // still fails closed on this same runtime database authority.
        let rest = admission_pool(url).and_then(|pool| {
            governed_executor(token, std::env::var("DISCORD_API_BASE").ok(), pool)
        });
        match rest {
            Ok(rest) => {
                let context = Arc::new(Context {
                    url: url.to_owned(),
                    pool: OnceCell::new(),
                    rest,
                    guild: guild.to_string(),
                    observation: ObservationLane::with_watch(None, RosterWatch::global()),
                    events_gate: JobGate::default(),
                });
                // The rank tick is the only website job with a Discord write
                // path: the ladder self-heal grants roles under the bot
                // identity. It obeys the same live-identity fence as the other
                // posting jobs, resolved once at boot (the token never changes
                // at runtime). A refused identity keeps the old non-nested
                // refusal and never grants.
                let rank_heal = activation.rank_heal_permitted();
                for (name, (kind, cadence, startup_jitter)) in NAMES
                    .into_iter()
                    .zip(website_tick_schedules(rand::random()))
                {
                    let context = context.clone();
                    let shutdown = shutdown.subscribe();
                    let rank_heal = rank_heal && matches!(kind, Kind::Rank);
                    registered.push(Job {
                        name,
                        cadence,
                        cadence_source: None,
                        startup_jitter,
                        timeout: Duration::from_secs(if matches!(kind, Kind::Counter) {
                            45
                        } else {
                            120
                        }),
                        action: Arc::new(move || {
                            let context = context.clone();
                            let shutdown = shutdown.clone();
                            Box::pin(async move {
                                tokio::select! {
                                    biased;
                                    _ = server::shutdown_requested(shutdown.clone()) => Ok(()),
                                    result = async {
                                        context.run_tick(kind, &shutdown, rank_heal).await
                                    } => result,
                                }
                            })
                        }),
                    });
                }
                let scheduled = scheduled_jobs::register(context.clone(), &activation);
                let scheduled_parked = scheduled.is_none();
                registered.extend(scheduled);
                if let Some(job) = crate::giveaway_runtime::register(context.clone(), &activation) {
                    registered.push(job);
                } else {
                    parked.push(crate::giveaway_runtime::REFRESH_JOB);
                }
                if let Some(job) =
                    crate::giveaway_runtime::register_draw(context.clone(), &activation)
                {
                    registered.push(job);
                } else {
                    parked.push(crate::giveaway_runtime::DRAW_JOB);
                }
                // The unban sweep shares the boot-composed member consumer:
                // one guild store across commands and sweep, never a second
                // same-guild consumer with its own local queues.
                if let Some(member) = member {
                    registered.push(member_runtime::sweep_job(member, context.rest.clone()));
                }
                let registration = community_jobs::register(context.clone());
                registered.extend(registration.jobs);
                parked = registration.parked;
                if scheduled_parked {
                    parked.push(scheduled_jobs::NAMES[0]);
                }
                if let Some(job) = feed_jobs::register(context.clone(), &activation) {
                    registered.push(job);
                } else {
                    parked.push(feed_jobs::NAME);
                }
                if let Some(job) = crate::lfg_jobs::register(context.clone(), &activation) {
                    registered.push(job);
                } else {
                    parked.push(crate::lfg_jobs::NAME);
                }
                // Repeat-history expiry rides the shared supervisor.
                if crate::automod_gateway::enabled() {
                    registered.push(crate::automod_gateway::expiry_job(automod));
                }
                match audit_runtime::register(context, shutdown.subscribe()) {
                    Some(job) => registered.push(job),
                    None => parked.extend(audit_runtime::NAMES),
                }
            }
            Err(_) => tracing::warn!("website jobs parked: invalid REST configuration"),
        }
    } else {
        tracing::info!("website jobs parked: gateway prerequisites missing");
    }

    // Retention scheduler: DB-only supervised job, registered even when the
    // Discord gateway is unconfigured. Missing/invalid/`off` mode or a
    // missing/unusable database parks the job without attempting destructive
    // work; the `/readyz` status entry exists either way.
    if let RetentionRegistration::Active(job, heat) = retention_registration(config) {
        if let Some((pool, guild)) = heat {
            registered.push(heat::job(pool, guild, voice_cache, gateway.gateway.clone()));
        }
        registered.push(job);
    }

    if let Some(service) = self_roles {
        registered.push(service.recovery_job());
    }
    registered.extend(crate::event_social::register(config));
    registered.extend(crate::steam_jobs::register(config, |key| {
        std::env::var(key).ok()
    }));
    let status = prepare_job_statuses(&registered, &parked, &shutdown).await?;
    let public = server::serve(listener, gateway, status.clone(), shutdown.clone());
    let http = async {
        match (receiver, eventsub_receiver) {
            (Some(receiver), Some(eventsub)) => {
                // Three listeners: combine the two private receivers first,
                // then supervise the pair against the public listener. First
                // termination still stops admission everywhere.
                let private = serve_listeners(
                    receiver.serve(shutdown.subscribe()),
                    eventsub.serve(shutdown.subscribe()),
                    shutdown.clone(),
                );
                serve_listeners(public, private, shutdown.clone()).await
            }
            (Some(receiver), None) => {
                serve_listeners(
                    public,
                    receiver.serve(shutdown.subscribe()),
                    shutdown.clone(),
                )
                .await
            }
            (None, Some(eventsub)) => {
                serve_listeners(
                    public,
                    eventsub.serve(shutdown.subscribe()),
                    shutdown.clone(),
                )
                .await
            }
            (None, None) => public.await,
        }
    };
    serve_jobs(registered, status, shutdown.clone(), http).await
}

/// Retention registration outcome: an active supervised job, or a parked
/// status entry with no job (safe mode, disabled, or no database).
enum RetentionRegistration {
    Active(Job, Option<(PgPool, u64)>),
    Parked,
}

/// Resolve the retention scheduler registration from the process environment
/// and the database binding alone: the job never needs a Discord token or
/// guild. Anything but the exact `execute` opt-in is dry run or parked, and
/// a missing/unusable database parks without attempting destructive work.
fn retention_registration(config: &Config) -> RetentionRegistration {
    let setting = std::env::var(crate::retention_jobs::MODE_SETTING).ok();
    let mode = match crate::retention_jobs::mode_from_setting(setting.as_deref()) {
        Ok(mode) => mode,
        Err(_) => {
            tracing::warn!(
                "retention parked: invalid TWO_RETENTION_MODE; expected dry-run, execute or off"
            );
            return RetentionRegistration::Parked;
        }
    };
    let Some(mode) = mode else {
        return RetentionRegistration::Parked;
    };
    let url = config
        .database_url
        .as_ref()
        .map(|secret| secret.expose().as_str().to_owned())
        .filter(|url| !url.is_empty());
    let Some(url) = url else {
        return RetentionRegistration::Parked;
    };
    match crate::retention_jobs::pool_from_url(&url) {
        Ok(pool) => {
            let heat = match (mode, crate::gateway_prerequisites(config)) {
                (two_bot_cutover::retention::RetentionMode::Execute, Ok((_, _, guild))) => {
                    Some((pool.clone(), guild))
                }
                _ => None,
            };
            RetentionRegistration::Active(crate::retention_jobs::job(pool, mode), heat)
        }
        Err(_) => {
            tracing::warn!("retention parked: invalid database configuration");
            RetentionRegistration::Parked
        }
    }
}

/// Prepare boot status, cancelling boot-owned siblings on registration failure.
async fn prepare_job_statuses(
    registered: &[Job],
    parked: &[&str],
    shutdown: &watch::Sender<bool>,
) -> std::io::Result<jobs::SharedStatus> {
    registered_statuses(registered, parked)
        .await
        .map_err(|error| {
            // The boot owner joins reconcile after serve returns, even when
            // registration fails before serve_jobs installs its shutdown guard.
            shutdown.send_replace(true);
            std::io::Error::other(error)
        })
}

async fn registered_statuses(
    registered: &[Job],
    parked: &[&str],
) -> Result<jobs::SharedStatus, jobs::UnregisteredJob> {
    // NAMES already carries the DB-only settings poll alongside the
    // REST-backed domains; maintenance jobs have their own entries.
    let mut names: Vec<&'static str> = NAMES
        .into_iter()
        .chain(community_jobs::NAMES)
        .chain(audit_runtime::NAMES)
        .chain(scheduled_jobs::NAMES)
        .chain(member_runtime::NAMES)
        .chain([RECOVERY_JOB_NAME])
        .chain([feed_jobs::NAME])
        .chain([crate::giveaway_runtime::REFRESH_JOB])
        .chain([crate::giveaway_runtime::DRAW_JOB])
        .chain([crate::lfg_jobs::NAME])
        .chain([crate::retention_jobs::NAME, heat::NAME])
        .chain(
            registered
                .iter()
                .map(|job| job.name)
                .filter(|&name| name == crate::steam_jobs::NAME),
        )
        .collect();
    if registered
        .iter()
        .any(|job| job.name == crate::event_social::NAME)
    {
        names.push(crate::event_social::NAME);
    }
    if crate::automod_gateway::enabled() {
        names.push(crate::automod_gateway::JOB_NAME);
    }
    // Start everything parked; the loop below unparks exactly the registered
    // jobs. Recovery alone must not make unavailable website/community jobs
    // look active, and an absent recovery job must not report live.
    let status = jobs::statuses(&names, true);
    {
        let mut entries = status.write().await;
        // Fail fast before unparking anything: an unknown name is a
        // registration bug, not a status to invent.
        jobs::check_registered(registered, &entries)?;
        for job in registered {
            // Proven by the check above: every registered name resolves.
            let Some(entry) = entries.get_mut(job.name) else {
                unreachable!("registered_statuses validated every job name: {}", job.name);
            };
            entry.parked = false;
        }
        for name in parked {
            if let Some(entry) = entries.get_mut(*name) {
                entry.parked = true;
            }
        }
    }
    Ok(status)
}

/// First listener termination stops admission everywhere and drains its sibling.
/// Both futures stay owned by serve_jobs; its existing HTTP drain bound applies.
pub(crate) async fn serve_listeners(
    public: impl std::future::Future<Output = std::io::Result<()>>,
    private: impl std::future::Future<Output = std::io::Result<()>>,
    shutdown: watch::Sender<bool>,
) -> std::io::Result<()> {
    tokio::pin!(public, private);
    let (public_finished, first) = tokio::select! {
        result = &mut public => (true, result),
        result = &mut private => (false, result),
    };
    let unexpected = !*shutdown.borrow();
    shutdown.send_replace(true);
    let sibling = if public_finished {
        private.await
    } else {
        public.await
    };
    first?;
    sibling?;
    if unexpected {
        return Err(std::io::Error::other("HTTP listener stopped unexpectedly"));
    }
    Ok(())
}

pub(crate) const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Own the production spawn/cancel/join path independently of job registration.
pub(crate) async fn serve_jobs(
    registered: Vec<Job>,
    status: jobs::SharedStatus,
    shutdown: watch::Sender<bool>,
    http: impl std::future::Future<Output = std::io::Result<()>>,
) -> std::io::Result<()> {
    // Registration failures must also cancel sibling tasks owned by boot.
    let shutdown = Shutdown(shutdown);
    // Fail fast before spawning the supervisor task or draining HTTP: its
    // completion is joined with `let _`, so a registration error returned from
    // inside the task would read as a silent idle instead of a boot failure.
    // The guard is scoped: the read lock must be released before the
    // supervisor spawns, or the jobs' first status write would block on it.
    {
        let statuses = status.read().await;
        jobs::check_registered(&registered, &statuses).map_err(std::io::Error::other)?;
    }
    let supervisor = tokio::spawn(jobs::supervise(registered, status, shutdown.0.subscribe()));
    let result = drain_http(http, shutdown.0.subscribe()).await;
    shutdown.0.send_replace(true);
    let _ = supervisor.await;
    result
}

/// Bound only HTTP draining; the owner must still join job cleanup afterward.
async fn drain_http(
    http: impl std::future::Future<Output = std::io::Result<()>>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    tokio::pin!(http);
    tokio::select! {
        biased;
        result = &mut http => result,
        _ = server::shutdown_requested(shutdown) => {
            tokio::time::timeout(HTTP_DRAIN_TIMEOUT, &mut http)
                .await
                .unwrap_or_else(|_| Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "HTTP shutdown drain timed out",
                )))
        }
    }
}

pub(crate) async fn get(rest: &ActionExecutor, path: &str) -> Result<Value, ErrorClass> {
    rest.get_json(path)
        .await
        .map_err(|_| ErrorClass::Rest)?
        .ok_or(ErrorClass::Rest)
}

/// [`get`] plus the raw wire-body length, for callers enforcing a wire-body
/// cap. The length is measured over the collected response bytes, never over
/// a re-serialization of the parsed value.
async fn get_with_body_len(
    rest: &ActionExecutor,
    path: &str,
) -> Result<(Value, usize), ErrorClass> {
    rest.get_json_with_body_len(path)
        .await
        .map_err(|_| ErrorClass::Rest)?
        .ok_or(ErrorClass::Rest)
}

fn snowflake(value: &Value) -> Result<u64, ErrorClass> {
    value
        .as_str()
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id != 0)
        .ok_or(ErrorClass::Rest)
}

fn roster_member(member: &Value) -> Result<RosterMember, ErrorClass> {
    let user = &member["user"];
    let id = snowflake(&user["id"])?;
    let is_bot = match user.get("bot") {
        None => false,
        Some(v) => v.as_bool().ok_or(ErrorClass::Rest)?,
    };
    let roles = member["roles"]
        .as_array()
        .ok_or(ErrorClass::Rest)?
        .iter()
        .map(|role| snowflake(role).map(|id| id.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RosterMember {
        user_id: id.to_string(),
        is_bot,
        roles,
    })
}

fn roster_page(page: &Value, after: &mut u64) -> Result<Vec<RosterMember>, ErrorClass> {
    let page = page.as_array().ok_or(ErrorClass::Rest)?;
    if page.len() > 1000 {
        return Err(ErrorClass::Rest);
    }
    let mut members = Vec::with_capacity(page.len());
    for member in page {
        let parsed = roster_member(member)?;
        let id = snowflake(&member["user"]["id"])?;
        if id <= *after {
            return Err(ErrorClass::Rest);
        }
        *after = id;
        members.push(parsed);
    }
    Ok(members)
}

pub(crate) enum RosterScan {
    Complete(Vec<RosterMember>),
    Truncated,
}

/// Only a confirmed 404 proves departure. Other failed reads, misbound user
/// identities and incomplete role facts are never an empty membership.
async fn rank_repair_member(
    rest: &ActionExecutor,
    guild: &str,
    member_id: &str,
) -> Result<Option<RosterMember>, ErrorClass> {
    let Some(value) = rest
        .get_json_strict(&format!("/guilds/{guild}/members/{member_id}"))
        .await
        .map_err(|_| ErrorClass::Rest)?
    else {
        return Ok(None);
    };
    let member = roster_member(&value)?;
    if member.user_id != member_id {
        return Err(ErrorClass::Rest);
    }
    Ok(Some(member))
}

/// Discord's paginated roster is the denominator, never approximate counts.
/// A full final page cannot prove completion; never expose a partial roster.
pub(crate) async fn roster(
    rest: &ActionExecutor,
    guild: &str,
    max_pages: usize,
) -> Result<RosterScan, ErrorClass> {
    let mut after = 0;
    let mut members = Vec::new();
    for _ in 0..max_pages {
        // No hidden retries: the page ceiling also bounds wire requests.
        let page = rest
            .get_json_once(&format!("/guilds/{guild}/members?limit=1000&after={after}"))
            .await
            .map_err(|_| ErrorClass::Rest)?
            .ok_or(ErrorClass::Rest)?;
        let page = roster_page(&page, &mut after)?;
        let complete = page.len() < 1000;
        members.extend(page);
        if complete {
            return Ok(RosterScan::Complete(members));
        }
    }
    Ok(RosterScan::Truncated)
}

/// Legacy BOT_FLOOR_MAX_PAGES: ten full pages plus one termination probe.
pub(crate) const BOT_FLOOR_MAX_PAGES: usize = 11;

/// Upper bound for the per-rung match count in the rank-ladder refusal log.
/// The diagnostic reports the raw count; only the log line is capped so one
/// misconfigured guild cannot bloat a warn line.
pub(crate) const RANK_LADDER_MATCH_LOG_CAP: usize = 99;

/// A daily floor scan is bounded independently of the website roster. A full
/// final page cannot prove completion, so discard the partial count. Exactly
/// 10,000 members completes via an empty eleventh page.
pub(crate) async fn bot_floor_scan(
    rest: &ActionExecutor,
    guild: &str,
) -> Result<two_bot_core::BotFloorScan, ErrorClass> {
    let mut after = 0;
    let mut bots = 0;
    for _ in 0..BOT_FLOOR_MAX_PAGES {
        // No hidden retries: the page ceiling also bounds wire requests.
        let page = rest
            .get_json_once(&format!("/guilds/{guild}/members?limit=1000&after={after}"))
            .await
            .map_err(|_| ErrorClass::Rest)?
            .ok_or(ErrorClass::Rest)?;
        let page = roster_page(&page, &mut after)?;
        bots += page.iter().filter(|member| member.is_bot).count() as i64;
        if page.len() < 1000 {
            return Ok(two_bot_core::BotFloorScan::Complete(bots));
        }
    }
    Ok(two_bot_core::BotFloorScan::Truncated)
}

fn raw_event(value: &Value, guild: &str) -> Result<RawScheduledEvent, ErrorClass> {
    if !value.is_object() || canonical_snowflake(&value["guild_id"]) != Some(guild) {
        return Err(ErrorClass::Rest);
    }
    let id = canonical_snowflake(&value["id"]).ok_or(ErrorClass::Rest)?;
    let channel_id = match value.get("channel_id") {
        None | Some(Value::Null) => None,
        Some(channel) => Some(
            canonical_snowflake(channel)
                .ok_or(ErrorClass::Rest)?
                .to_owned(),
        ),
    };
    let optional = |name: &str| match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(ErrorClass::Rest),
    };
    Ok(RawScheduledEvent {
        id: Some(id.to_owned()),
        name: optional("name")?,
        scheduled_start_time: optional("scheduled_start_time")?,
        scheduled_end_time: optional("scheduled_end_time")?,
        channel_id,
        description: optional("description")?,
        status: value["status"].as_i64(),
    })
}

/// Cap on Discord role grants per rank tick. The cutover incident repaired 5
/// members; above this the tick heals nothing and fails closed as
/// [`ErrorClass::Configuration`], so a mass misconfiguration can never become
/// a mass grant. Each member needs at most four grants (five rungs).
pub(crate) const MAX_RANK_SELF_HEAL_GRANTS_PER_TICK: usize = 25;

/// Audit-log reason on every rank self-heal grant (ASCII, far under the
/// 512-char `X-Audit-Log-Reason` bound the executor enforces).
pub(crate) const RANK_SELF_HEAL_AUDIT_REASON: &str =
    "rank ladder self-heal: grant missing lower rank roles";

const HOME_RANK_ROLE_IDS: &str = "TWO_HOME_RANK_ROLE_IDS";

#[derive(Clone, Copy)]
enum RankLadderConfig<'a> {
    ByName { rank_heal: bool },
    HomeRoleIds(&'a str),
}

impl<'a> RankLadderConfig<'a> {
    fn for_guild(guild: &str, configured: Option<&'a str>, rank_heal: bool) -> Self {
        match (guild, configured) {
            (LIVE_GUILD_ID, Some(ids)) => Self::HomeRoleIds(ids),
            _ => Self::ByName { rank_heal },
        }
    }

    fn resolve(self, guild: &str, guild_object: &Value) -> Result<Vec<RankRole>, ErrorClass> {
        let roles = guild_object["roles"].as_array().ok_or(ErrorClass::Rest)?;
        match self {
            Self::HomeRoleIds(ids) => {
                if guild != LIVE_GUILD_ID || guild_object["id"].as_str() != Some(guild) {
                    return Err(ErrorClass::Rest);
                }
                resolve_home_rank_roles(ids, roles)
            }
            Self::ByName { .. } => resolve_named_rank_roles(roles),
        }
    }

    fn may_heal(self) -> bool {
        matches!(self, Self::ByName { rank_heal: true })
    }
}

/// Require a complete, one-to-one binding for the home read path. A new role
/// with the same name cannot stand in for a missing configured role.
fn configured_home_rank_roles(configured: &str) -> Option<Vec<RankRole>> {
    let mut entries = configured.split(',');
    let mut ladder: Vec<RankRole> = Vec::with_capacity(RankKey::ALL.len());
    for key in RankKey::ALL {
        let (label, role_id) = entries.next()?.split_once('=')?;
        let snowflake = role_id.parse::<u64>().ok()?;
        if label != key.key()
            || snowflake == 0
            || snowflake.to_string() != role_id
            || role_id == LIVE_GUILD_ID
            || ladder.iter().any(|rung| rung.role_id == role_id)
        {
            return None;
        }
        ladder.push(RankRole {
            key,
            role_id: role_id.to_owned(),
        });
    }
    entries.next().is_none().then_some(ladder)
}

fn resolve_home_rank_roles(configured: &str, roles: &[Value]) -> Result<Vec<RankRole>, ErrorClass> {
    let Some(ladder) = configured_home_rank_roles(configured) else {
        tracing::warn!(
            job = "rank",
            "configured rank ladder invalid; publication skipped"
        );
        return Err(ErrorClass::Configuration);
    };
    let mut failures = Vec::new();
    for rung in &ladder {
        let mut matches = roles
            .iter()
            .filter(|role| role["id"].as_str() == Some(rung.role_id.as_str()));
        let failure = match (matches.next(), matches.next()) {
            (None, _) => "missing",
            (Some(_), Some(_)) => "duplicated",
            (Some(role), None) if role["managed"].as_bool() != Some(false) => {
                "unverified role type"
            }
            (Some(_), None) => continue,
        };
        failures.push(format!("{} {failure}", rung.key.label()));
    }
    if failures.is_empty() {
        return Ok(ladder);
    }
    tracing::warn!(
        job = "rank",
        failures = %failures.join("; "),
        "configured rank ladder unusable; publication skipped"
    );
    Err(ErrorClass::Configuration)
}

fn resolve_named_rank_roles(roles: &[Value]) -> Result<Vec<RankRole>, ErrorClass> {
    let roles = roles
        .iter()
        .map(|role| {
            let id = snowflake(&role["id"])?;
            let name = role["name"].as_str().ok_or(ErrorClass::Rest)?;
            Ok((id.to_string(), name.to_owned()))
        })
        .collect::<Result<Vec<_>, ErrorClass>>()?;
    if let Some(ladder) = match_rank_roles(&roles) {
        return Ok(ladder);
    }
    // Report only fixed labels and bounded match counts, never wire values.
    let detail = diagnose_rank_roles(&roles)
        .iter()
        .map(|failure| {
            let (outcome, count) = match failure.problem {
                RankRungProblem::Missing => ("missing", 0),
                RankRungProblem::Ambiguous { matches } => {
                    ("ambiguous", matches.min(RANK_LADDER_MATCH_LOG_CAP))
                }
            };
            format!("{} {outcome} matches={count}", failure.key.label())
        })
        .collect::<Vec<_>>()
        .join("; ");
    tracing::warn!(
        job = "rank",
        failures = %if detail.is_empty() { "unknown" } else { &detail },
        "rank ladder unusable; publication skipped"
    );
    Err(ErrorClass::Configuration)
}

/// Heal-phase Discord failures keep precise classes: a confirmed refusal
/// (hierarchy, permissions, unknown role) proves the ladder cannot be healed
/// and reads as [`ErrorClass::Configuration`]; wire uncertainty stays
/// [`ErrorClass::Rest`] for the next tick. Nothing publishes either way.
fn heal_error(error: DiscordError) -> ErrorClass {
    match error {
        DiscordError::Rejected(_) => ErrorClass::Configuration,
        _ => ErrorClass::Rest,
    }
}

/// Revalidate each candidate in `plan` immediately before its grant, then
/// report whether repair completed (`true`) or stopped mid-heal (`false`).
/// Completion still requires authoritative post-repair verification before
/// publication; Discord grants already applied cannot be rolled back.
/// Fails closed before any mutation when the plan is empty or over bound,
/// when the guild roles carry no provable hierarchy, or when any target sits
/// at or above the bot's highest role. The original candidate queue never
/// grows: at most 25 eligibility reads and 25 grants, even under role churn.
async fn heal_rank_ladder(
    rest: &ActionExecutor,
    guild: &str,
    guild_roles: &Value,
    plan: &[RankHeal],
    shutdown: &watch::Receiver<bool>,
) -> Result<bool, ErrorClass> {
    if plan.is_empty() {
        tracing::warn!(
            job = "rank",
            "rank ladder not nested with no healable rungs; publication skipped"
        );
        return Err(ErrorClass::Configuration);
    }
    if plan.len() > MAX_RANK_SELF_HEAL_GRANTS_PER_TICK {
        tracing::warn!(
            job = "rank",
            grants = plan.len(),
            max = MAX_RANK_SELF_HEAL_GRANTS_PER_TICK,
            "rank self-heal over bound; publication skipped"
        );
        return Err(ErrorClass::Configuration);
    }
    if publication_stopped(shutdown) {
        return Ok(false);
    }
    // Hierarchy inputs come from the already-fetched guild object, so a
    // nested ladder never pays for them. A role without a numeric id or
    // position cannot be proven below the bot: fail closed.
    let Some(roles_array) = guild_roles.as_array() else {
        tracing::warn!(
            job = "rank",
            "rank self-heal cannot read guild roles; publication skipped"
        );
        return Err(ErrorClass::Configuration);
    };
    let ladder_roles = roles_array
        .iter()
        .map(|role| {
            let id = snowflake(&role["id"])?;
            let name = role["name"].as_str().ok_or(ErrorClass::Rest)?;
            Ok((id.to_string(), name.to_owned()))
        })
        .collect::<Result<Vec<_>, ErrorClass>>()?;
    let ladder = match_rank_roles(&ladder_roles).ok_or(ErrorClass::Configuration)?;
    let mut positions = HashMap::new();
    for role in roles_array {
        let (Some(id), Some(position)) = (role["id"].as_str(), role["position"].as_i64()) else {
            tracing::warn!(
                job = "rank",
                "rank self-heal cannot prove role hierarchy; publication skipped"
            );
            return Err(ErrorClass::Configuration);
        };
        positions.insert(id.to_owned(), position);
    }
    let bot_id = rest.current_bot_user_id().await.map_err(heal_error)?;
    let guild_id: u64 = guild.parse().map_err(|_| ErrorClass::Configuration)?;
    let bot_roles = rest
        .member_role_ids(guild_id, bot_id)
        .await
        .map_err(heal_error)?;
    let bot_highest = bot_roles
        .iter()
        .filter_map(|id| positions.get(id).copied())
        .max();
    let Some(bot_highest) = bot_highest else {
        tracing::warn!(
            job = "rank",
            "rank self-heal cannot read the bot hierarchy; publication skipped"
        );
        return Err(ErrorClass::Configuration);
    };
    for grant in plan {
        let position = positions.get(&grant.role_id).copied();
        if position.is_none_or(|position| position >= bot_highest) {
            tracing::warn!(
                job = "rank",
                member = grant.member_id.as_str(),
                role = grant.key.label(),
                "rank self-heal target at or above the bot; publication skipped"
            );
            return Err(ErrorClass::Configuration);
        }
    }
    for grant in plan {
        if publication_stopped(shutdown) {
            return Ok(false);
        }
        let observed = rank_repair_member(rest, guild, &grant.member_id)
            .await
            .inspect_err(|_| {
                tracing::warn!(
                    job = "rank",
                    "rank self-heal eligibility unverified; publication skipped"
                );
            })?;
        let Some(member) = observed else {
            continue;
        };
        // Targets were already filtered against the tick's fixed raid windows.
        // Recompute this member's current missing rungs, never trusting the old
        // higher rank or a previously successful PUT as eligibility evidence.
        if !plan_rank_heal(std::slice::from_ref(&member), &ladder, &[]).contains(grant) {
            continue;
        }
        if publication_stopped(shutdown) {
            return Ok(false);
        }
        rest.set_member_role(
            guild,
            &grant.member_id,
            &grant.role_id,
            true,
            RANK_SELF_HEAL_AUDIT_REASON,
        )
        .await
        .map_err(heal_error)?;
        tracing::info!(
            job = "rank",
            member = grant.member_id.as_str(),
            role = grant.key.label(),
            "rank ladder self-heal grant applied; observation pending"
        );
    }
    Ok(true)
}

/// Cancel queued/in-flight observations directly, without waiting for the job
/// supervisor to abort us. Biased selection discards a simultaneously-ready REST
/// result; publication fences also cover shutdown arriving during that poll.
/// This cannot undo a database commit already submitted before shutdown.
///
/// `rank_heal` is the boot-resolved live-identity fence for the rank ladder
/// self-heal: only the rank tick consults it, and only a permitted identity
/// may grant roles. Every other kind ignores it.
pub(crate) async fn run_once(
    kind: Kind,
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    observation: &ObservationLane,
    shutdown: &watch::Receiver<bool>,
    rank_heal: bool,
) -> Result<(), ErrorClass> {
    let home_roles = if matches!(kind, Kind::Rank) && guild == LIVE_GUILD_ID {
        std::env::var_os(HOME_RANK_ROLE_IDS)
    } else {
        None
    };
    let rank_config = RankLadderConfig::for_guild(
        guild,
        home_roles
            .as_ref()
            .map(|value| value.to_str().unwrap_or_default()),
        rank_heal,
    );
    tokio::select! {
        biased;
        _ = server::shutdown_requested(shutdown.clone()) => Ok(()),
        result = snapshot_once(kind, pool, rest, guild, observation, shutdown, rank_config) => result,
    }
}

fn publication_stopped(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

/// Raw scheduled-events response-body cap, 1 MiB (bounded-claim decision §4).
/// Bodies over this refuse as [`ErrorClass::Rest`] before any row reaches
/// storage; the last good snapshot is kept by construction.
pub(crate) const MAX_SCHEDULED_EVENTS_BODY_BYTES: usize = 1_048_576;

/// Maximum age at the events publication boundary. This is independent of
/// the ten-minute poll cadence: it bounds the pending observation, not the
/// lifetime of the last good mirror between ticks.
pub(crate) const MAX_SCHEDULED_EVENTS_SNAPSHOT_AGE: time::Duration = time::Duration::minutes(5);

/// Strict five-minute age predicate: only observations strictly older than
/// [`MAX_SCHEDULED_EVENTS_SNAPSHOT_AGE`] are stale. Exactly five minutes old
/// is still fresh. Pure so the boundary pins deterministically; the seam
/// samples `now` at the gate and passes it in.
fn snapshot_age_exceeded(observed: time::OffsetDateTime, now: time::OffsetDateTime) -> bool {
    now - observed > MAX_SCHEDULED_EVENTS_SNAPSHOT_AGE
}

/// One Events snapshot attempt with the observation stamp injected.
/// Production stamps `observed_at` from the real clock in [`snapshot_once`]
/// immediately before the GET; age-bound tests inject a fixed stamp here
/// instead of waiting for a slow response.
///
/// Whole-response gates, in order: the raw wire-body cap (including unknown
/// fields and JSON-insignificant bytes), shape/normalization, then snapshot
/// age before storage. Older-than-five-minute observations skip the whole
/// replacement, including empty snapshots, with `StaleSnapshot`. The store's
/// independent epoch claim still rejects older-than-committed observations.
pub(crate) async fn snapshot_events_once(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    shutdown: &watch::Receiver<bool>,
    observed_at: &str,
) -> Result<(), ErrorClass> {
    let (response, body_len) = get_with_body_len(
        rest,
        &format!("/guilds/{guild}/scheduled-events?with_user_count=true"),
    )
    .await?;
    // Measure the wire bytes, not the parsed value: an unknown-field pad must
    // count toward the cap exactly like a long description does, and
    // JSON-insignificant bytes (whitespace, duplicate keys, \uXXXX escapes)
    // count as Discord sent them. A re-serialized measure would compact those
    // away and admit an over-cap body.
    if body_len > MAX_SCHEDULED_EVENTS_BODY_BYTES {
        return Err(ErrorClass::Rest);
    }
    let raw = response
        .as_array()
        .ok_or(ErrorClass::Rest)?
        .iter()
        .map(|value| raw_event(value, guild))
        .collect::<Result<Vec<_>, _>>()?;
    let events = normalize_events(&raw).ok_or(ErrorClass::Rest)?;
    if publication_stopped(shutdown) {
        return Ok(());
    }
    let observed =
        time::OffsetDateTime::parse(observed_at, &time::format_description::well_known::Rfc3339)
            .map_err(|_| ErrorClass::Configuration)?;
    if snapshot_age_exceeded(observed, time::OffsetDateTime::now_utc()) {
        tracing::warn!(
            job = "events",
            skip = ?ScheduledEventsSkip::StaleSnapshot,
            "snapshot exceeded the age bound; publication skipped"
        );
        return Ok(());
    }
    // Epoch-claim gate (main #1472): a strictly older fetch rolls the whole
    // swap back and reports StaleSnapshot; the tick logs the skip and keeps
    // the newer snapshot.
    match replace_events(pool, guild, observed_at, &events).await {
        Ok(None) => Ok(()),
        Ok(Some(skip)) => {
            // Warn, not info: the runner never overlaps ticks
            // (`jobs.rs` skips while one is active), so a lost claim
            // means wall-clock skew froze the whole events mirror until
            // real time passes the stored epoch.
            tracing::warn!(
                job = "events",
                skip = ?skip,
                "stale snapshot lost the epoch claim; publication skipped"
            );
            Ok(())
        }
        Err(_) => Err(ErrorClass::Database),
    }
}

async fn snapshot_once(
    kind: Kind,
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    observation: &ObservationLane,
    shutdown: &watch::Receiver<bool>,
    rank_config: RankLadderConfig<'_>,
) -> Result<(), ErrorClass> {
    if matches!(kind, Kind::Events) {
        // Stamp the snapshot before the GET, not after: the mirror's
        // last-observed-wins `updated_at` must describe when the observation
        // began, so a mutation that lands while the GET is in flight keeps
        // its newer row instead of being overwritten by this older fetch.
        let fetched_at = now_iso();
        return snapshot_events_once(pool, rest, guild, shutdown, &fetched_at).await;
    }
    // Both kinds publish the denominator. Hold one shared lane from the first
    // observation through commit so a slow rank tick cannot overwrite a newer
    // counter roster. Events use independent tables and do not take this lock.
    let mut lane = observation.lock().await;
    if publication_stopped(shutdown) {
        return Ok(());
    }
    // A tick takes the roster and puts it back only on success.
    let previous = lane.take();
    let Some(windows) = read_raid_windows(pool, guild)
        .await
        .map_err(|_| ErrorClass::Database)?
    else {
        tracing::info!(
            job = if matches!(kind, Kind::Counter) {
                "counter"
            } else {
                "rank"
            },
            "raid history ungrounded; publication skipped"
        );
        return Ok(());
    };
    if publication_stopped(shutdown) {
        return Ok(());
    }
    // Reuse a current roster; the raid windows above are read every tick, so
    // the published count is the one a full scan would produce.
    let current_generation = observation.watch.generation();
    let mut observed = match previous {
        Some(previous) if previous.is_current(guild, Instant::now(), current_generation) => {
            previous
        }
        _ => match scan_roster(kind, rest, guild, observation).await? {
            Some(scanned) => scanned,
            None => return Ok(()),
        },
    };
    if publication_stopped(shutdown) {
        return Ok(());
    }
    if matches!(kind, Kind::Counter) {
        let reading = build_counter_reading(&observed.members, &windows).ok_or(ErrorClass::Rest)?;
        let count =
            i32::try_from(reading.human_member_count).map_err(|_| ErrorClass::Configuration)?;
        if publication_stopped(shutdown) {
            return Ok(());
        }
        write_counter(pool, guild, &now_iso(), count)
            .await
            .map_err(|_| ErrorClass::Database)?;
        *lane = Some(observed);
        return Ok(());
    }
    let guild_object = get(rest, &format!("/guilds/{guild}")).await?;
    let ladder = rank_config.resolve(guild, &guild_object)?;
    let mut snapshot =
        build_community_snapshot(&observed.members, &ladder, &windows).ok_or(ErrorClass::Rest)?;
    if !snapshot.nested {
        // Freshness before grants: a reused roster can be minutes old.
        if observed.started_at.elapsed() > MAX_SHARED_ROSTER_AGE {
            observed = match scan_roster(kind, rest, guild, observation).await? {
                Some(scanned) => scanned,
                None => return Ok(()),
            };
            if publication_stopped(shutdown) {
                return Ok(());
            }
            snapshot = build_community_snapshot(&observed.members, &ladder, &windows)
                .ok_or(ErrorClass::Rest)?;
        }
    }
    let mut healed = false;
    if !snapshot.nested {
        // Non-cumulative members (hand-granted higher rank without the lower
        // rungs) self-heal: grant the missing rungs with an audit reason,
        // bounded and hierarchy-fenced, then rebuild and re-verify. The heal
        // grants roles under the bot identity, so a refused identity keeps
        // the old refusal and never touches the wire.
        if !rank_config.may_heal() {
            tracing::warn!(
                job = "rank",
                "rank ladder not nested; self-heal refused for this identity; publication skipped"
            );
            return Err(ErrorClass::Configuration);
        }
        let mut members = std::mem::take(&mut observed.members);
        healed = true;
        let plan = plan_rank_heal(&members, &ladder, &windows);
        if !heal_rank_ladder(rest, guild, &guild_object["roles"], &plan, shutdown).await? {
            return Ok(());
        }
        // Refresh every affected member, including skipped candidates. The
        // initial plan bounds this set at 25. Only observed roles may enter the
        // snapshot; a successful PUT is not proof the role stuck or stayed.
        let mut affected: Vec<&str> = plan.iter().map(|grant| grant.member_id.as_str()).collect();
        affected.sort_unstable();
        affected.dedup();
        for member_id in affected {
            if publication_stopped(shutdown) {
                return Ok(());
            }
            let observed = rank_repair_member(rest, guild, member_id)
                .await
                .inspect_err(|_| {
                    tracing::warn!(
                        job = "rank",
                        "rank self-heal post-repair state unverified; publication skipped"
                    );
                })?;
            if let Some(observed) = observed {
                let member = members
                    .iter_mut()
                    .find(|member| member.user_id == member_id)
                    .ok_or(ErrorClass::Rest)?;
                *member = observed;
            } else {
                members.retain(|member| member.user_id != member_id);
            }
        }
        snapshot = build_community_snapshot(&members, &ladder, &windows).ok_or(ErrorClass::Rest)?;
        if !snapshot.nested {
            tracing::warn!(
                job = "rank",
                "rank ladder still not nested after self-heal; publication skipped"
            );
            return Err(ErrorClass::Configuration);
        }
        tracing::info!(
            job = "rank",
            "rank ladder self-healed: verified observed nested roles"
        );
    }
    if publication_stopped(shutdown) {
        return Ok(());
    }
    write_rank_snapshot(pool, guild, &now_iso(), &snapshot)
        .await
        .map_err(|error| match error {
            WebsiteStoreError::Invariant { .. } => ErrorClass::Configuration,
            _ => ErrorClass::Database,
        })?;
    // A healed roster was edited per member, so the next tick rescans.
    if !healed {
        *lane = Some(observed);
    }
    Ok(())
}
